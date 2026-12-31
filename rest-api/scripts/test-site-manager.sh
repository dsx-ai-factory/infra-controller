#!/bin/bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

#
# Site Manager E2E Test Suite
#
# PURPOSE:
# Exercises the deployed Site Manager through its own HTTPS listener, against
# the real Cert Manager, the real Kubernetes API and the chart's own flags,
# mounts and certificates. The Rust unit tests cover the handlers against fakes;
# nothing but this covers the deployment.
#
# RUN:
#   make rest-kind-reset        # creates the cluster and deploys the chart
#   make test-site-manager-e2e  # this script
#
# WHAT WE'RE TESTING:
# 1. The bootstrap handshake: a Site is created, its OTP is exchanged for
#    client credentials, and the OTP is spent exactly once.
# 2. Roll reopens a completed handshake with a new passcode.
# 3. Authorization decides on the client certificate the connection carried:
#    none, untrusted, trusted-but-not-allowed, and allowed. Then the same
#    callers under AUDIT, which serves them all.
# 4. Cert Manager is a hard dependency of the credentials route only: with it
#    down the route fails and the rest of the service keeps serving.
# 5. A terminating pod drains through its graceful path rather than being
#    killed.
# 6. Request metrics are labelled with the route template.
# 7. Renewing the serving certificate and the Cert Manager client identity is
#    picked up by the running process, without a restart.
# 8. Rotation does not disturb identity: a renewed operator certificate carries
#    the same SPIFFE name and is still allowed, and credentials issued to a
#    Site are a fresh certificate every time.
# 9. Invalid Site UUIDs (query/path injection, non-RFC-1123 names) are rejected
#    before reaching Kubernetes and cannot hang on watches or spend a real OTP.
#
# WHAT IT CANNOT TEST:
# The chart passes --tls-cert-path, so the self-issued certificate path in
# manager.rs never runs here; its retry loop is covered by the Rust tests.
# Case 5 asserts the graceful path ran, not that zero requests were dropped:
# `kubectl port-forward` binds one pod, so the host cannot keep calling the
# Service while that pod goes away.
# Case 7 covers the two leaf certificates, which are the two the service
# rereads. Both CA roots -- the client CA the authorizer trusts, and the CA it
# verifies Cert Manager with -- are read once at startup, so rolling either
# needs a restart. Rolling a root here would mean reissuing everything in the
# cluster from a new one, so that behaviour is pinned by the Rust tests
# instead.
#

set -euo pipefail

NAMESPACE=${NAMESPACE:-nico-rest}
DEPLOYMENT=${DEPLOYMENT:-nico-rest-site-manager}
SERVICE=${SERVICE:-nico-rest-site-manager}
SERVICE_PORT=${SERVICE_PORT:-8100}
LOCAL_PORT=${LOCAL_PORT:-18100}
CERT_MANAGER_DEPLOYMENT=${CERT_MANAGER_DEPLOYMENT:-nico-rest-cert-manager}
# The keypair the listener serves with, reread on a timer rather than at start.
SERVING_SECRET=${SERVING_SECRET:-site-manager-tls}
# Issued by the chart with an allowlisted SPIFFE identity, for operator tooling
# that reaches the Site routes directly.
OPERATOR_SECRET=${OPERATOR_SECRET:-site-manager-operator-tls}
# Site Manager's own client identity. Signed by the same CA, so it is trusted,
# but it is not on the Site route allowlist, which is what makes it the
# forbidden caller below.
CLIENT_SECRET=${CLIENT_SECRET:-site-manager-client-tls}
TRUST_DOMAIN=${TRUST_DOMAIN:-nico.local}

BASE="https://localhost:${LOCAL_PORT}"
PASSED=0
FAILED=0
TMP=""
PF_PID=""
SITE_UUID=""
MODE_CHANGED=false
REPLICAS_CHANGED=false

pass() {
    echo "PASS: $1"
    PASSED=$((PASSED + 1))
}

fail() {
    echo "FAIL: $1"
    FAILED=$((FAILED + 1))
}

section() {
    echo ""
    echo "=============================================================================="
    echo "$1"
    echo "=============================================================================="
}

cleanup() {
    local status=$?
    set +e
    if [[ -n "$SITE_UUID" && -n "$PF_PID" ]]; then
        call DELETE "/v1/site/${SITE_UUID}" "" --cert "$TMP/operator.crt" --key "$TMP/operator.key" >/dev/null
    fi
    if [[ "$MODE_CHANGED" == true ]]; then
        echo "Restoring SITE_AUTH_MODE=ENFORCE"
        kubectl -n "$NAMESPACE" set env "deployment/$DEPLOYMENT" SITE_AUTH_MODE=ENFORCE >/dev/null
        kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s >/dev/null
    fi
    if [[ "$REPLICAS_CHANGED" == true ]]; then
        echo "Restoring replicas=1"
        kubectl -n "$NAMESPACE" scale "deployment/$DEPLOYMENT" --replicas=1 >/dev/null
    fi
    kubectl -n "$NAMESPACE" scale "deployment/$CERT_MANAGER_DEPLOYMENT" --replicas=1 >/dev/null 2>&1
    [[ -n "$PF_PID" ]] && kill "$PF_PID" 2>/dev/null
    [[ -n "$TMP" ]] && rm -rf "$TMP"
    return $status
}
trap cleanup EXIT

# Calls Site Manager and prints the status code. The body lands in $TMP/body.
# The listener is reached through a port-forward, so its certificate names the
# Service rather than localhost and the server side goes unverified; the client
# certificate under test is still presented and checked.
call() {
    local method=$1 path=$2 body=$3
    shift 3
    if [[ -n "$body" ]]; then
        curl -sk -o "$TMP/body" -w '%{http_code}' -X "$method" "${BASE}${path}" \
            -H 'Content-Type: application/json' -d "$body" "$@"
    else
        curl -sk -o "$TMP/body" -w '%{http_code}' -X "$method" "${BASE}${path}" "$@"
    fi
}

operator() { call "$1" "$2" "$3" --cert "$TMP/operator.crt" --key "$TMP/operator.key"; }

# A port-forward binds one pod, so anything that replaces pods needs a new one.
port_forward() {
    if [[ -n "$PF_PID" ]]; then
        kill "$PF_PID" 2>/dev/null || true
    fi
    kubectl -n "$NAMESPACE" port-forward "svc/$SERVICE" "${LOCAL_PORT}:${SERVICE_PORT}" >/dev/null 2>&1 &
    PF_PID=$!
    curl -sk --retry 30 --retry-all-errors --retry-delay 1 --retry-max-time 30 \
        -o /dev/null "${BASE}/healthz" \
        || { echo "Site Manager did not answer /healthz"; exit 1; }
}

# The serial the listener is presenting right now, on a connection opened for
# the purpose. A renewal only shows up on a new connection.
serving_serial() {
    openssl s_client -connect "localhost:${LOCAL_PORT}" </dev/null 2>/dev/null \
        | openssl x509 -noout -serial 2>/dev/null | cut -d= -f2
}

cert_serial() { openssl x509 -in "$1" -noout -serial | cut -d= -f2; }

spiffe_san() {
    openssl x509 -in "$1" -noout -text \
        | sed -n '/X509v3 Subject Alternative Name:/{n;s/.*URI:\([^, ]*\).*/\1/p;}'
}

dns_san() {
    openssl x509 -in "$1" -noout -text \
        | sed -n '/X509v3 Subject Alternative Name:/{n;s/.*DNS:\([^, ]*\).*/\1/p;}'
}

secret_digest() {
    local crt
    crt=$(kubectl -n "$NAMESPACE" get "secret/$1" -o jsonpath='{.data.tls\.crt}' 2>/dev/null) || return 1
    [[ -n "$crt" ]] || return 1
    printf '%s' "$crt" | openssl dgst -sha256 | awk '{print $NF}'
}

# Nothing in the chart renews during a test run -- the leaves last 2160h -- so
# renewal is forced. cmctl is the supported way; without it, deleting the
# Secret makes cert-manager reissue into a new one.
renew_certificate() {
    local name=$1
    if command -v cmctl >/dev/null 2>&1; then
        cmctl renew "$name" -n "$NAMESPACE" >/dev/null
    else
        kubectl -n "$NAMESPACE" delete "secret/$name" >/dev/null
    fi
}

# Polls `command` until it succeeds and its output differs from `before`, or the
# deadline.
wait_for_change() {
    local before=$1 deadline=$((SECONDS + $2))
    shift 2
    local now
    while ((SECONDS < deadline)); do
        if now=$("$@") && [[ -n "$now" && "$now" != "$before" ]]; then
            echo "$now"
            return 0
        fi
        sleep 5
    done
    return 1
}

wait_for_log() {
    local needle=$1 deadline=$((SECONDS + $2))
    while ((SECONDS < deadline)); do
        if kubectl -n "$NAMESPACE" logs "deployment/$DEPLOYMENT" --tail=2000 2>/dev/null \
            | grep -q "$needle"; then
            return 0
        fi
        sleep 5
    done
    return 1
}

# `rollout status` returns as soon as the desired replica is Ready, while an
# old or scaled-down pod may still be Terminating. Wait for it to disappear so
# neither `port-forward`, `logs`, nor `pod_identity` can land on the dying one.
wait_for_single_pod() {
    local deadline=$((SECONDS + 60)) count=0
    while ((SECONDS < deadline)); do
        count=$(kubectl -n "$NAMESPACE" get pods -l app="$DEPLOYMENT" --no-headers 2>/dev/null | wc -l | tr -d ' ')
        if (( count == 1 )); then
            return 0
        fi
        sleep 1
    done
    echo "timed out waiting for a single $DEPLOYMENT pod (saw $count)" >&2
    return 1
}

# Identifies the running pod closely enough to tell a reload from a restart.
pod_identity() {
    kubectl -n "$NAMESPACE" get pods -l app="$DEPLOYMENT" \
        -o jsonpath='{.items[0].metadata.uid}/{.items[0].status.containerStatuses[0].restartCount}'
}

# Repeats a call until it answers `want`, for the ones whose dependency may
# still be settling behind a Service that just gained an endpoint. Reports the
# last status either way, so the caller still decides whether that is a pass.
retry_status() {
    local want=$1 attempts=$2 status
    shift 2
    while ((attempts-- > 0)); do
        status=$("$@")
        if [[ "$status" == "$want" ]]; then
            break
        fi
        sleep 5
    done
    echo "$status"
}

expect_status() {
    local want=$1 got=$2 what=$3
    if [[ "$got" == "$want" ]]; then
        pass "$what (HTTP $got)"
    else
        fail "$what: wanted HTTP $want, got $got -- $(head -c 200 "$TMP/body")"
    fi
}

field() { jq -r "$1" < "$TMP/body"; }

# -----------------------------------------------------------------------------
# Preconditions
# -----------------------------------------------------------------------------
section "Preconditions"

for tool in kubectl curl jq openssl uuidgen; do
    command -v "$tool" >/dev/null 2>&1 || { echo "$tool is required"; exit 1; }
done
kubectl cluster-info >/dev/null 2>&1 || { echo "no reachable cluster; run make rest-kind-reset"; exit 1; }

kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s
kubectl -n "$NAMESPACE" rollout status "deployment/$CERT_MANAGER_DEPLOYMENT" --timeout=120s

mode=$(kubectl -n "$NAMESPACE" get "deployment/$DEPLOYMENT" \
    -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="SITE_AUTH_MODE")].value}')
if [[ "$mode" != "ENFORCE" ]]; then
    echo "This suite expects the chart default SITE_AUTH_MODE=ENFORCE, found '${mode:-unset}'"
    exit 1
fi

TMP=$(mktemp -d)
for secret in "$OPERATOR_SECRET:operator" "$CLIENT_SECRET:workload"; do
    name=${secret%%:*}
    out=${secret##*:}
    kubectl -n "$NAMESPACE" get "secret/$name" -o jsonpath='{.data.tls\.crt}' | base64 -d > "$TMP/$out.crt"
    kubectl -n "$NAMESPACE" get "secret/$name" -o jsonpath='{.data.tls\.key}' | base64 -d > "$TMP/$out.key"
done

# Self-signed, and deliberately carrying an identity that *is* on the allowlist,
# so a rejection can only come from the chain failing rather than the name.
# Written as a config rather than -addext, which LibreSSL does not take.
cat > "$TMP/stranger.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions    = v3
prompt             = no

[dn]
CN = stranger

[v3]
basicConstraints = critical,CA:FALSE
keyUsage         = critical,digitalSignature,keyEncipherment
extendedKeyUsage = clientAuth
subjectAltName   = URI:spiffe://${TRUST_DOMAIN}/${NAMESPACE}/sa/nico-rest-api
EOF
openssl req -x509 -sha256 -nodes -newkey rsa:2048 -days 1 \
    -keyout "$TMP/stranger.key" -out "$TMP/stranger.crt" \
    -config "$TMP/stranger.cnf" -extensions v3 \
    2>/dev/null

port_forward
pass "Site Manager answers /healthz over TLS"

# -----------------------------------------------------------------------------
# 1. The bootstrap handshake
# -----------------------------------------------------------------------------
section "1. Bootstrap handshake"

SITE_UUID=$(uuidgen | tr 'A-Z' 'a-z')
status=$(operator POST /v1/site \
    "{\"siteuuid\":\"${SITE_UUID}\",\"name\":\"e2e\",\"provider\":\"e2e\",\"fcorg\":\"e2e-org\"}")
expect_status 200 "$status" "an allowed caller creates a Site"

status=$(operator GET "/v1/site/${SITE_UUID}" "")
expect_status 200 "$status" "the new Site reads back"
otp=$(field .otp)
[[ "$(field .bootstrapstate)" == "AwaitHandshake" ]] \
    && pass "a new Site awaits its handshake" \
    || fail "a new Site awaits its handshake: got $(field .bootstrapstate)"
[[ "$(field .otpexpiry)" != "null" ]] \
    && pass "the OTP carries an RFC 3339 expiry" \
    || fail "the OTP carries an RFC 3339 expiry: got null"

# No client certificate: a Site bootstrapping itself has none yet.
status=$(call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"${otp}\"}")
expect_status 200 "$status" "a Site with no certificate exchanges its OTP"
for key in certificate key cacertificate; do
    [[ -n "$(field ".$key // empty")" ]] \
        && pass "the credentials carry a $key" \
        || fail "the credentials carry a $key"
done

status=$(operator GET "/v1/site/${SITE_UUID}" "")
[[ "$(field .bootstrapstate)" == "HandshakeComplete" ]] \
    && pass "the handshake is recorded as complete" \
    || fail "the handshake is recorded as complete: got $(field .bootstrapstate)"

status=$(call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"${otp}\"}")
expect_status 500 "$status" "the same OTP cannot be spent twice"
grep -q "OTP already used" "$TMP/body" \
    && pass "a replayed OTP says it was already used" \
    || fail "a replayed OTP says it was already used: $(head -c 200 "$TMP/body")"

# -----------------------------------------------------------------------------
# 2. Roll reopens the handshake
# -----------------------------------------------------------------------------
section "2. Roll and register"

status=$(operator POST "/v1/site/register/${SITE_UUID}" "")
expect_status 200 "$status" "an allowed caller registers the Site"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
[[ "$(field .bootstrapstate)" == "RegistrationComplete" ]] \
    && pass "registration is recorded" \
    || fail "registration is recorded: got $(field .bootstrapstate)"

status=$(operator POST "/v1/site/roll/${SITE_UUID}" "")
expect_status 200 "$status" "an allowed caller rolls the OTP"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
rolled=$(field .otp)
[[ "$rolled" != "$otp" ]] \
    && pass "rolling issues a different passcode" \
    || fail "rolling issues a different passcode"
[[ "$(field .bootstrapstate)" == "AwaitHandshake" ]] \
    && pass "rolling reopens the handshake" \
    || fail "rolling reopens the handshake: got $(field .bootstrapstate)"

status=$(call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"${rolled}\"}")
expect_status 200 "$status" "the rolled OTP is exchangeable"

# -----------------------------------------------------------------------------
# 3. Authorization
# -----------------------------------------------------------------------------
section "3. Authorization (ENFORCE)"

probe_uuid=$(uuidgen | tr 'A-Z' 'a-z')
probe_body="{\"siteuuid\":\"${probe_uuid}\",\"name\":\"probe\",\"provider\":\"e2e\",\"fcorg\":\"e2e-org\"}"

status=$(call POST /v1/site "$probe_body")
expect_status 401 "$status" "a caller with no certificate is refused"
status=$(call POST /v1/site "$probe_body" --cert "$TMP/stranger.crt" --key "$TMP/stranger.key")
expect_status 401 "$status" "a caller signed by another CA is refused"
status=$(call POST /v1/site "$probe_body" --cert "$TMP/workload.crt" --key "$TMP/workload.key")
expect_status 403 "$status" "a trusted caller outside the allowlist is forbidden"

status=$(call GET /healthz "")
expect_status 200 "$status" "the probe route stays open to an anonymous caller"
status=$(call GET /version "")
expect_status 200 "$status" "the version route stays open to an anonymous caller"

section "3b. Authorization (AUDIT)"

kubectl -n "$NAMESPACE" set env "deployment/$DEPLOYMENT" SITE_AUTH_MODE=AUDIT >/dev/null
MODE_CHANGED=true
kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s >/dev/null
wait_for_single_pod
port_forward

status=$(call POST /v1/site "$probe_body")
expect_status 200 "$status" "AUDIT serves a caller with no certificate"
status=$(call DELETE "/v1/site/${probe_uuid}" "")
expect_status 200 "$status" "AUDIT serves the delete that cleans it up"

kubectl -n "$NAMESPACE" logs "deployment/$DEPLOYMENT" --tail=200 > "$TMP/audit.log" 2>/dev/null || true
grep -q "Site Manager authorization rejected caller" "$TMP/audit.log" \
    && pass "AUDIT logs the caller it would have turned away" \
    || fail "AUDIT logs the caller it would have turned away"

kubectl -n "$NAMESPACE" set env "deployment/$DEPLOYMENT" SITE_AUTH_MODE=ENFORCE >/dev/null
kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s >/dev/null
MODE_CHANGED=false
wait_for_single_pod
port_forward
pass "the deployment is back in ENFORCE"

# -----------------------------------------------------------------------------
# 4. Cert Manager is a dependency of the credentials route only
# -----------------------------------------------------------------------------
section "4. Cert Manager unavailable"

status=$(operator POST "/v1/site/roll/${SITE_UUID}" "")
expect_status 200 "$status" "a fresh OTP is issued before Cert Manager goes away"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
orphan_otp=$(field .otp)

kubectl -n "$NAMESPACE" scale "deployment/$CERT_MANAGER_DEPLOYMENT" --replicas=0 >/dev/null
kubectl -n "$NAMESPACE" wait --for=delete pod -l app="$CERT_MANAGER_DEPLOYMENT" --timeout=60s >/dev/null 2>&1 || true

# Two answers are correct here, and which arrives depends on the cluster rather
# than on this service. Once kube-proxy has reprogrammed for a Service with no
# endpoints the connection is refused at once, the handler fails and answers its
# own 500. Until then the connection hangs instead, and the 5s request deadline
# answers 503 first -- the Go service did the same, its handler timeout being
# shorter than its 20s Cert Manager timeout too. Polled rather than asserted
# outright, so a run that catches the window still tests the thing that matters:
# the route fails and the OTP survives it.
deadline=$((SECONDS + 60))
while ((SECONDS < deadline)); do
    status=$(call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"${orphan_otp}\"}")
    if [[ "$status" == "500" ]]; then
        break
    fi
    sleep 5
done

case "$status" in
500)
    pass "credentials fail while Cert Manager is down (HTTP 500, the handler refused)"
    grep -q "Error getting creds" "$TMP/body" \
        && pass "the refusal names the step that failed" \
        || fail "the refusal names the step that failed: $(head -c 200 "$TMP/body")"
    ;;
503)
    pass "credentials fail while Cert Manager is down (HTTP 503, the request deadline)"
    ;;
*)
    fail "credentials fail while Cert Manager is down: wanted HTTP 500 or 503, got $status"
    ;;
esac

status=$(operator GET "/v1/site/${SITE_UUID}" "")
[[ "$(field .bootstrapstate)" == "AwaitHandshake" ]] \
    && pass "a failed issue leaves the OTP spendable" \
    || fail "a failed issue leaves the OTP spendable: got $(field .bootstrapstate)"
status=$(call GET /healthz "")
expect_status 200 "$status" "the rest of the service keeps serving"

kubectl -n "$NAMESPACE" scale "deployment/$CERT_MANAGER_DEPLOYMENT" --replicas=1 >/dev/null
kubectl -n "$NAMESPACE" rollout status "deployment/$CERT_MANAGER_DEPLOYMENT" --timeout=120s >/dev/null
status=$(retry_status 200 12 call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"${orphan_otp}\"}")
expect_status 200 "$status" "credentials succeed once Cert Manager returns"

# -----------------------------------------------------------------------------
# 5. A terminating pod drains
# -----------------------------------------------------------------------------
section "5. Graceful shutdown"

kubectl -n "$NAMESPACE" scale "deployment/$DEPLOYMENT" --replicas=2 >/dev/null
REPLICAS_CHANGED=true
kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s >/dev/null

victim=$(kubectl -n "$NAMESPACE" get pods -l app="$DEPLOYMENT" \
    -o jsonpath='{.items[0].metadata.name}')
kubectl -n "$NAMESPACE" logs -f "$victim" > "$TMP/victim.log" 2>/dev/null &
logs_pid=$!

started=$SECONDS
kubectl -n "$NAMESPACE" delete "pod/$victim" --grace-period=30 --wait=true >/dev/null
elapsed=$((SECONDS - started))
kill "$logs_pid" 2>/dev/null || true

if (( elapsed < 25 )); then
    pass "the pod terminated in ${elapsed}s, well inside its 30s grace period"
else
    fail "the pod took ${elapsed}s, which suggests it was killed rather than drained"
fi
for line in "received a shutdown signal" "shutting down the server" "shut down the server"; do
    grep -q "$line" "$TMP/victim.log" \
        && pass "the shutdown log records '$line'" \
        || fail "the shutdown log records '$line'"
done

kubectl -n "$NAMESPACE" scale "deployment/$DEPLOYMENT" --replicas=1 >/dev/null
kubectl -n "$NAMESPACE" rollout status "deployment/$DEPLOYMENT" --timeout=120s >/dev/null
REPLICAS_CHANGED=false
wait_for_single_pod
port_forward

# -----------------------------------------------------------------------------
# 6. Metrics carry the route template
# -----------------------------------------------------------------------------
section "6. Metrics"

metric_value() {
    awk -v metric="$1" '$1 == metric { print $2; found = 1; exit } END { if (!found) print 0 }' "$TMP/body"
}

OTHER_SITE_UUID=$(uuidgen | tr 'A-Z' 'a-z')

status=$(call GET /metrics "")
expect_status 200 "$status" "the metrics route answers before the reads"
before_count=$(metric_value 'nico_rest_site_manager_http_duration_seconds_count{method="GET",path="/v1/site/:uuid"}')

status=$(operator GET "/v1/site/${SITE_UUID}" "")
expect_status 200 "$status" "a read of an existing Site to count"
status=$(operator GET "/v1/site/${OTHER_SITE_UUID}" "")
expect_status 404 "$status" "a read of a second Site ID to count"
status=$(call GET /metrics "")
expect_status 200 "$status" "the metrics route answers"
after_count=$(metric_value 'nico_rest_site_manager_http_duration_seconds_count{method="GET",path="/v1/site/:uuid"}')

grep -q 'nico_rest_site_manager_http_requests_total{method="GET",path="/v1/site/:uuid",status_code="200"}' "$TMP/body" \
    && grep -q 'nico_rest_site_manager_http_requests_total{method="GET",path="/v1/site/:uuid",status_code="404"}' "$TMP/body" \
    && [[ $((after_count - before_count)) -eq 2 ]] \
    && pass "requests for two Site IDs share the /v1/site/:uuid route label" \
    || fail "requests for two Site IDs share the /v1/site/:uuid route label"

if grep -qE "${SITE_UUID}|${OTHER_SITE_UUID}" "$TMP/body"; then
    fail "metrics omit concrete Site UUIDs"
else
    pass "metrics omit concrete Site UUIDs"
fi

# -----------------------------------------------------------------------------
# 7. A renewal reaches the running process
# -----------------------------------------------------------------------------
section "7. Certificate rotation without a restart"

# A renewed Secret takes up to the kubelet's sync period to reach the mounted
# volume, and up to one refresh tick after that. Both renewals are forced
# together so the suite waits through that once rather than twice.
ROTATION_TIMEOUT=${ROTATION_TIMEOUT:-240}

pod_before=$(pod_identity)
serving_serial_before=$(serving_serial)
serving_digest_before=$(secret_digest "$SERVING_SECRET")
client_digest_before=$(secret_digest "$CLIENT_SECRET")
[[ -n "$serving_serial_before" ]] \
    && pass "the listener presents a readable certificate" \
    || fail "the listener presents a readable certificate"

renew_certificate "$SERVING_SECRET"
renew_certificate "$CLIENT_SECRET"

wait_for_change "$serving_digest_before" 120 secret_digest "$SERVING_SECRET" >/dev/null \
    && pass "cert-manager reissued the serving certificate" \
    || fail "cert-manager reissued the serving certificate"
wait_for_change "$client_digest_before" 120 secret_digest "$CLIENT_SECRET" >/dev/null \
    && pass "cert-manager reissued the client identity" \
    || fail "cert-manager reissued the client identity"

if serving_serial_after=$(wait_for_change "$serving_serial_before" "$ROTATION_TIMEOUT" serving_serial); then
    pass "the listener presents the renewed certificate (${serving_serial_before:0:16} -> ${serving_serial_after:0:16})"
else
    fail "the listener still presents ${serving_serial_before:0:16} after ${ROTATION_TIMEOUT}s"
fi
wait_for_log "reloaded the renewed serving certificate" 60 \
    && pass "the reload is logged" \
    || fail "the reload is logged"

wait_for_log "reloaded the rotated Cert Manager client identity" "$ROTATION_TIMEOUT" \
    && pass "the rotated Cert Manager identity is logged as reloaded" \
    || fail "the rotated Cert Manager identity is logged as reloaded"

[[ "$(pod_identity)" == "$pod_before" ]] \
    && pass "the same pod served throughout, with no container restart" \
    || fail "the pod was replaced or restarted: $pod_before -> $(pod_identity)"

# Both sides of the rotation still work: the listener on its new keypair, and
# the Cert Manager mutual TLS on its new identity.
status=$(operator GET "/v1/site/${SITE_UUID}" "")
expect_status 200 "$status" "an authorized request succeeds on the renewed listener"
status=$(operator POST "/v1/site/roll/${SITE_UUID}" "")
expect_status 200 "$status" "rolling succeeds after rotation"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
status=$(retry_status 200 6 call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"$(field .otp)\"}")
expect_status 200 "$status" "Cert Manager accepts the rotated client identity"
jq -r .certificate < "$TMP/body" > "$TMP/issued-1.crt"

# -----------------------------------------------------------------------------
# 8. Rotation does not disturb identity
# -----------------------------------------------------------------------------
section "8. Identity across rotation"

san_before=$(spiffe_san "$TMP/operator.crt")
serial_before=$(cert_serial "$TMP/operator.crt")
operator_digest_before=$(secret_digest "$OPERATOR_SECRET")

renew_certificate "$OPERATOR_SECRET"
wait_for_change "$operator_digest_before" 120 secret_digest "$OPERATOR_SECRET" >/dev/null \
    && pass "cert-manager reissued the operator certificate" \
    || fail "cert-manager reissued the operator certificate"

# Read straight from the Secret, so this needs no propagation into any pod.
kubectl -n "$NAMESPACE" get "secret/$OPERATOR_SECRET" -o jsonpath='{.data.tls\.crt}' | base64 -d > "$TMP/operator.crt"
kubectl -n "$NAMESPACE" get "secret/$OPERATOR_SECRET" -o jsonpath='{.data.tls\.key}' | base64 -d > "$TMP/operator.key"

[[ "$(cert_serial "$TMP/operator.crt")" != "$serial_before" ]] \
    && pass "the operator certificate is a different certificate" \
    || fail "the operator certificate is a different certificate"
[[ "$(spiffe_san "$TMP/operator.crt")" == "$san_before" ]] \
    && pass "it carries the same SPIFFE identity ($san_before)" \
    || fail "its SPIFFE identity changed: $san_before -> $(spiffe_san "$TMP/operator.crt")"

# The allowlist names identities, so a new certificate under the same name is
# allowed without the deployment being told anything.
status=$(operator GET "/v1/site/${SITE_UUID}" "")
expect_status 200 "$status" "the renewed operator certificate is still allowed"

# Credentials issued to a Site are minted per request, not cached.
status=$(operator POST "/v1/site/roll/${SITE_UUID}" "")
status=$(operator GET "/v1/site/${SITE_UUID}" "")
status=$(retry_status 200 6 call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}\",\"otp\":\"$(field .otp)\"}")
expect_status 200 "$status" "a second exchange issues credentials"
jq -r .certificate < "$TMP/body" > "$TMP/issued-2.crt"
[[ "$(cert_serial "$TMP/issued-1.crt")" != "$(cert_serial "$TMP/issued-2.crt")" ]] \
    && pass "each exchange issues a fresh certificate" \
    || fail "two exchanges returned the same certificate"
issued_san_1=$(dns_san "$TMP/issued-1.crt")
issued_san_2=$(dns_san "$TMP/issued-2.crt")
if [[ -n "$issued_san_1" && "$issued_san_1" == "$issued_san_2" && "$issued_san_1" == "${SITE_UUID}.client."?* ]]; then
    pass "both carry the Site's DNS identity ($issued_san_1)"
else
    fail "expected both issued certificates to carry DNS SAN ${SITE_UUID}.client.<domain>, got '${issued_san_1}' and '${issued_san_2}'"
fi

# -----------------------------------------------------------------------------
# 9. Invalid Site UUIDs never reach Kubernetes
# -----------------------------------------------------------------------------
section "9. Invalid Site UUIDs"

# Reopen the Site's handshake so a query-injected siteuuid would spend a live
# OTP if it reached kube-apiserver.
status=$(operator POST "/v1/site/roll/${SITE_UUID}" "")
expect_status 200 "$status" "rolling reopens the handshake for the injection checks"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
live_otp=$(field .otp)

status=$(call POST /v1/sitecreds '{"siteuuid":"x?watch=true","otp":"y"}')
expect_status 500 "$status" "a watch-injected siteuuid on /v1/sitecreds is rejected without hanging"
grep -q "Site x?watch=true not found" "$TMP/body" \
    && pass "the watch-injected siteuuid answers with the not-found message" \
    || fail "the watch-injected siteuuid answers with the not-found message: $(head -c 200 "$TMP/body")"

status=$(call POST /v1/sitecreds "{\"siteuuid\":\"${SITE_UUID}?pretty=false\",\"otp\":\"${live_otp}\"}")
expect_status 500 "$status" "a query-injected siteuuid with a live OTP is rejected"
status=$(operator GET "/v1/site/${SITE_UUID}" "")
[[ "$(field .bootstrapstate)" == "AwaitHandshake" ]] \
    && pass "the query-injected request left the real Site's OTP unspent" \
    || fail "the query-injected request spent the real Site's OTP: got $(field .bootstrapstate)"

status=$(operator POST /v1/site '{"siteuuid":"x?watch=true","name":"invalid"}')
expect_status 400 "$status" "creating a Site with an invalid UUID is refused"

for encoded in "x%3Fwatch=true" "a%2Fb"; do
    status=$(operator GET "/v1/site/${encoded}" "")
    expect_status 404 "$status" "GET /v1/site/${encoded} is rejected as not found"
    status=$(operator DELETE "/v1/site/${encoded}" "")
    expect_status 404 "$status" "DELETE /v1/site/${encoded} is rejected as not found"
    status=$(operator POST "/v1/site/roll/${encoded}" "")
    expect_status 404 "$status" "POST /v1/site/roll/${encoded} is rejected as not found"
    status=$(operator POST "/v1/site/register/${encoded}" "")
    expect_status 404 "$status" "POST /v1/site/register/${encoded} is rejected as not found"
done

# -----------------------------------------------------------------------------
section "Summary"
echo "Passed: $PASSED"
echo "Failed: $FAILED"
[[ "$FAILED" -eq 0 ]]
