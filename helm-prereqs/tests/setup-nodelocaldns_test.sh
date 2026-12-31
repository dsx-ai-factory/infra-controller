#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# setup.sh's cluster DNS check. On a Kubespray cluster the bundled NodeLocal
# DNSCache DaemonSet is created only when the DaemonSet is confirmed missing:
# an existing one that is not ready yet (for example, mid-rollout) is waited
# for and never replaced, and a failed lookup or create stops setup unless the
# DaemonSet appeared meanwhile. Without Kubespray's ConfigMap, only CoreDNS is
# checked.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT

dns_check="$(sed -n '/^_SETUP_PHASE="cluster DNS check"$/,/^# 1\. local-path-provisioner/p' \
    "${SCRIPT_DIR}/../setup.sh")"
[[ "${dns_check}" == *"kubectl get configmap nodelocaldns"* ]] ||
    { echo "could not extract the cluster DNS check" >&2; exit 1; }
printf 'set -euo pipefail\n%s\n' "${dns_check}" > "${TEST_TMP_DIR}/check.sh"

mkdir "${TEST_TMP_DIR}/bin"
cat > "${TEST_TMP_DIR}/bin/kubectl" <<'FAKE_KUBECTL'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${CASE_DIR}/calls"
# DAEMONSET: ready, unready, missing, or error (every DaemonSet query fails).
case "$*" in
    'get configmap nodelocaldns -n kube-system') [[ "${DAEMONSET}" != none ]] ;;
    'get daemonset nodelocaldns -n kube-system --ignore-not-found -o name')
        case "${DAEMONSET}" in
            missing) ;;
            error) echo "Unable to connect to the server: net/http: TLS handshake timeout" >&2; exit 1 ;;
            *) echo daemonset.apps/nodelocaldns ;;
        esac ;;
    *'jsonpath={.status.numberReady}')
        case "${DAEMONSET}" in ready) echo 3 ;; unready) echo 1 ;; *) exit 1 ;; esac ;;
    *'jsonpath={.status.desiredNumberScheduled}')
        case "${DAEMONSET}" in ready|unready) echo 3 ;; *) exit 1 ;; esac ;;
    'create -f operators/nodelocaldns-daemonset.yaml') [[ "${CREATE}" == ok ]] ;;
    'get daemonset nodelocaldns -n kube-system -o name') [[ "${CREATE}" == exists ]] ;;
    'rollout status daemonset/nodelocaldns -n kube-system --timeout=120s') ;;
    *'jsonpath={.status.readyReplicas}'|*'jsonpath={.spec.replicas}') echo 2 ;;
    *) echo "unexpected kubectl $*" >&2; exit 2 ;;
esac
FAKE_KUBECTL
printf '#!/bin/sh\n' > "${TEST_TMP_DIR}/bin/sleep"
chmod +x "${TEST_TMP_DIR}/bin/"*

run_case() {  # name, DaemonSet state (ready|unready|missing|error|none), create result (ok|fail|exists)
    CASE_DIR="${TEST_TMP_DIR}/$1"
    mkdir "${CASE_DIR}"
    : > "${CASE_DIR}/calls"
    CASE_DIR="${CASE_DIR}" DAEMONSET="$2" CREATE="$3" PATH="${TEST_TMP_DIR}/bin:${PATH}" \
        bash "${TEST_TMP_DIR}/check.sh" > "${CASE_DIR}/out" 2>&1
}

fail() {
    echo "$1" >&2
    cat "${CASE_DIR}/out" "${CASE_DIR}/calls" >&2
    exit 1
}

writes() { grep -E '^(apply|create|replace|patch|delete) ' "${CASE_DIR}/calls" || true; }

run_case ready ready ok || fail "ready DaemonSet: check failed"
[[ -z "$(writes)" ]] || fail "ready DaemonSet: changed"
! grep -q '^rollout status' "${CASE_DIR}/calls" || fail "ready DaemonSet: waited for"

run_case unready unready ok || fail "unready DaemonSet: check failed"
[[ -z "$(writes)" ]] || fail "unready DaemonSet: the bundled DaemonSet replaced it"
grep -q '^rollout status daemonset/nodelocaldns' "${CASE_DIR}/calls" || fail "unready DaemonSet: not waited for"

run_case missing missing ok || fail "missing DaemonSet: check failed"
[[ "$(writes)" == 'create -f operators/nodelocaldns-daemonset.yaml' ]] || fail "missing DaemonSet: not created"
grep -q '^rollout status daemonset/nodelocaldns' "${CASE_DIR}/calls" || fail "missing DaemonSet: not waited for"

if run_case lookup-error error ok; then
    fail "failed DaemonSet lookup: setup continued"
fi
[[ -z "$(writes)" ]] || fail "failed DaemonSet lookup: changed the cluster"

if run_case create-fails missing fail; then
    fail "failed create: setup continued"
fi
! grep -q '^rollout status' "${CASE_DIR}/calls" || fail "failed create: waited for a DaemonSet that was not created"

run_case create-race missing exists || fail "DaemonSet created meanwhile: check failed"
grep -q '^rollout status daemonset/nodelocaldns' "${CASE_DIR}/calls" || fail "DaemonSet created meanwhile: not waited for"

run_case kubeadm none ok || fail "no Kubespray ConfigMap: check failed"
! grep -q 'daemonset' "${CASE_DIR}/calls" || fail "no Kubespray ConfigMap: NodeLocal DNSCache touched"
grep -q 'DNS OK — CoreDNS' "${CASE_DIR}/out" || fail "no Kubespray ConfigMap: CoreDNS not checked"

echo "PASS: setup.sh NodeLocal DNSCache check"
