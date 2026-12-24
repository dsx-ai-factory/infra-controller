#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# setup.sh's site CA bootstrap, with and without Vault. With
# certManager.siteRoot.create false the site-root Certificate template renders
# nothing: setup neither renders nor waits for it, and requires the supplied
# Secret site-root with tls.crt, tls.key and ca.crt, not issued by cert-manager,
# and no Certificate left from a generated site-root. The generated (default)
# path is asserted too.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT

# From the render arguments to phase 3.
section="$(awk '/^_SITE_CA_RENDER_ARGS=\(/ { p = 1 } /^# 3\. vault/ { exit } p' \
    "${SCRIPT_DIR}/../setup.sh")"
[[ "${section}" == *"kubectl apply --server-side --field-manager=helm"* ]] ||
    { echo "could not extract the site CA bootstrap from setup.sh" >&2; exit 1; }
printf 'set -euo pipefail\n%s\n' "${section}" > "${TEST_TMP_DIR}/bootstrap.sh"

mkdir "${TEST_TMP_DIR}/bin"
cat > "${TEST_TMP_DIR}/bin/helm" <<'FAKE_HELM'
#!/usr/bin/env bash
printf 'helm %s\n' "$*" >> "${CASE_DIR}/calls"
out=""
while [[ $# -gt 0 ]]; do
    if [[ "$1" == --show-only ]]; then
        case "$2" in
            templates/site-root-certificate.yaml)
                case "${RENDER}" in
                    empty|none) echo "Error: could not find template templates/site-root-certificate.yaml in chart" >&2; exit 1 ;;
                    error) echo "Error: values parse failure" >&2; exit 1 ;;
                esac
                out+=$'---\nkind: Certificate\nname: site-root\n' ;;
            templates/site-issuer.yaml)
                [[ "${RENDER}" != none ]] || { echo "Error: could not find template templates/site-issuer.yaml in chart" >&2; exit 1; }
                out+=$'---\nkind: ClusterIssuer\nname: site-issuer\n' ;;
            templates/vault-tls-certs.yaml) out+=$'---\nkind: Certificate\nname: vault-tls\n' ;;
        esac
        shift
    fi
    shift
done
printf '%s' "${out}"
FAKE_HELM
cat > "${TEST_TMP_DIR}/bin/kubectl" <<'FAKE_KUBECTL'
#!/usr/bin/env bash
printf 'kubectl %s\n' "$*" >> "${CASE_DIR}/calls"
case "$*" in
    'get certificate site-root -n cert-manager --ignore-not-found -o name')
        case "${LEFTOVER}" in
            yes) echo certificate.cert-manager.io/site-root ;;
            error) echo "Unable to connect to the server" >&2; exit 1 ;;
        esac ;;
    'get secret site-root -n cert-manager -o go-template='*) printf '%s' "${KEYS}" ;;
    'get secret site-root -n cert-manager -o jsonpath={.metadata.annotations.cert-manager\.io/certificate-name}')
        [[ "${LEFTOVER}" != issued ]] || printf other ;;
    apply*) cat >> "${CASE_DIR}/applied" ;;
    'create namespace vault'|wait*) ;;
    *) echo "unexpected kubectl $*" >&2; exit 2 ;;
esac
exit 0
FAKE_KUBECTL
chmod +x "${TEST_TMP_DIR}/bin/"*

# name, INSTALL_VAULT, site-root render (rendered|empty|error, or none: site-issuer renders nothing either), Secret keys, leftover Certificate (yes|no|error), or issued: a Secret another Certificate issued
run_case() {
    CASE_DIR="${TEST_TMP_DIR}/$1"
    mkdir "${CASE_DIR}"
    : > "${CASE_DIR}/calls"
    : > "${CASE_DIR}/applied"
    CASE_DIR="${CASE_DIR}" INSTALL_VAULT="$2" RENDER="$3" KEYS="$4" LEFTOVER="$5" \
        CERT_MANAGER_NS=cert-manager VAULT_NS=vault REGISTRY_PULL_SECRET='' \
        PATH="${TEST_TMP_DIR}/bin:${PATH}" bash "${TEST_TMP_DIR}/bootstrap.sh" > "${CASE_DIR}/out" 2>&1
}

fail() {
    echo "$1" >&2
    cat "${CASE_DIR}/out" "${CASE_DIR}/calls" >&2
    exit 1
}

for vault in true false; do
    run_case "generated-${vault}" "${vault}" rendered "" no || fail "generated site-root (vault ${vault}): bootstrap failed"
    grep -q 'name: site-root' "${CASE_DIR}/applied" || fail "generated site-root (vault ${vault}): not applied"
    grep -q 'wait --for=condition=Ready certificate/site-root' "${CASE_DIR}/calls" ||
        fail "generated site-root (vault ${vault}): not waited for"

    run_case "supplied-${vault}" "${vault}" empty "ca.crt tls.crt tls.key " no ||
        fail "supplied site-root (vault ${vault}): bootstrap failed"
    ! grep -q 'name: site-root' "${CASE_DIR}/applied" || fail "supplied site-root (vault ${vault}): Certificate applied"
    grep -q 'name: site-issuer' "${CASE_DIR}/applied" || fail "supplied site-root (vault ${vault}): site-issuer not applied"
    ! grep -q 'wait --for=condition=Ready certificate/site-root' "${CASE_DIR}/calls" ||
        fail "supplied site-root (vault ${vault}): waited for a Certificate that does not exist"
done
CASE_DIR="${TEST_TMP_DIR}/supplied-true"
grep -q 'name: vault-tls' "${CASE_DIR}/applied" || fail "supplied site-root with Vault: Vault TLS Certificates not applied"

run_case supplied-both false none "ca.crt tls.crt tls.key " no || fail "supplied site-root and site-issuer: bootstrap failed"
! grep -Eq '^kubectl (apply|wait)' "${CASE_DIR}/calls" || fail "supplied site-root and site-issuer: applied or waited"

for missing in tls.crt tls.key ca.crt; do
    keys=" ca.crt tls.crt tls.key "
    if run_case "missing-${missing}" false empty "${keys/ ${missing} / }" no; then
        fail "supplied site-root without ${missing}: bootstrap did not stop"
    fi
    grep -q "Secret cert-manager/site-root has no ${missing}" "${CASE_DIR}/out" ||
        fail "supplied site-root without ${missing}: the error does not name the key"
    [[ ! -s "${CASE_DIR}/applied" ]] || fail "supplied site-root without ${missing}: applied before stopping"
done

if run_case leftover false empty "ca.crt tls.crt tls.key " yes; then
    fail "leftover site-root Certificate: bootstrap did not stop"
fi
grep -q 'certificate/site-root in cert-manager still manages Secret site-root' "${CASE_DIR}/out" ||
    fail "leftover site-root Certificate: no error"
[[ ! -s "${CASE_DIR}/applied" ]] || fail "leftover site-root Certificate: applied before stopping"

if run_case issued false empty "ca.crt tls.crt tls.key " issued; then
    fail "site-root issued by cert-manager: bootstrap did not stop"
fi
grep -q 'site-root was issued by cert-manager for Certificate other' "${CASE_DIR}/out" ||
    fail "site-root issued by cert-manager: no error"
[[ ! -s "${CASE_DIR}/applied" ]] || fail "site-root issued by cert-manager: applied before stopping"

if run_case lookup-error false empty "ca.crt tls.crt tls.key " error; then
    fail "failed Certificate lookup: bootstrap did not stop"
fi
[[ ! -s "${CASE_DIR}/applied" ]] || fail "failed Certificate lookup: applied before stopping"

if run_case render-error false error "" no; then
    fail "render error: bootstrap did not stop"
fi
grep -q 'values parse failure' "${CASE_DIR}/out" || fail "render error: Helm's message is not shown"

echo "PASS: setup.sh site CA bootstrap with a generated and a supplied site-root"
