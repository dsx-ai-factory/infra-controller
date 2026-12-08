#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SETUP_SH="${SCRIPT_DIR}/../setup.sh"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT
TEST_LOG="${TEST_TMP_DIR}/helm.log"
export TEST_LOG

extract() {
    local definition
    definition="$(sed -n "/^$1()/,/^}/p" "${SETUP_SH}")"
    if [[ -z "${definition}" ]]; then
        echo "could not extract $1 from setup.sh" >&2
        exit 1
    fi
    eval "${definition}"
}
for fn in _version_lt _nico_prereqs_manifest _records_eso_v1beta1 \
    _reject_unstaged_eso_upgrade; do
    extract "${fn}"
done

# The gate's target version is read from helmfile.yaml by release name.
version_reader="$(sed -n '/^_ESO_STAGING_VERSION=/,/^fi$/p' "${SETUP_SH}")"
read_version() {
    (SCRIPT_DIR="$1"; eval "${version_reader}"; printf '%s' "${_ESO_CHART_VERSION}")
}
mkdir -p "${TEST_TMP_DIR}/reordered" "${TEST_TMP_DIR}/pinned"
cat > "${TEST_TMP_DIR}/pinned/helmfile.yaml" <<'EOF'
repositories:
  - name: external-secrets
    url: https://charts.external-secrets.io
releases:
  - name: vault
    chart: hashicorp/vault
    version: "0.1.0"
  - name: external-secrets
    chart: external-secrets/external-secrets
    version: "9.8.7"
EOF
# A version-less external-secrets block must not borrow the next release's version.
cat > "${TEST_TMP_DIR}/reordered/helmfile.yaml" <<'EOF'
releases:
  - name: external-secrets
    chart: external-secrets/external-secrets
  - name: argo-cd
    chart: argo/argo-cd
    version: "7.0.0"
EOF
if [[ "$(read_version "${TEST_TMP_DIR}/pinned")" != "9.8.7" ]]; then
    echo "setup.sh did not read the external-secrets release version by name" >&2
    exit 1
fi
if reordered_output="$(read_version "${TEST_TMP_DIR}/reordered" 2>&1)"; then
    echo "setup.sh accepted a version from another release: ${reordered_output}" >&2
    exit 1
fi
_ESO_STAGING_VERSION="0.16.2"
_ESO_CHART_VERSION="$(read_version "${SCRIPT_DIR}/..")"

mkdir -p "${TEST_TMP_DIR}/bin"
cat > "${TEST_TMP_DIR}/bin/helm" <<'FAKE_HELM'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${TEST_LOG}"

release() { printf '[{"name":"%s","status":"%s","chart":"%s"}]\n' "$1" "$2" "$3"; }

case "$*" in
    'list -n external-secrets --all -o json --filter ^external-secrets$')
        case "${ESO}" in
            error) exit 1 ;;
            absent) echo '[]' ;;
            pending) release external-secrets pending-upgrade "external-secrets-${TARGET}" ;;
            *) release external-secrets deployed "external-secrets-${ESO}" ;;
        esac
        ;;
    'list -n nico-system --all -o json --filter ^nico-prereqs$')
        case "${PREREQS}" in
            absent) echo '[]' ;;
            *) release nico-prereqs deployed nico-prereqs-0.1.0 ;;
        esac
        ;;
    'get manifest nico-prereqs -n nico-system')
        printf -- '---\napiVersion: external-secrets.io/%s\nkind: ClusterSecretStore\n' "${PREREQS}"
        ;;
    *)
        echo "unexpected helm call: $*" >&2
        exit 1
        ;;
esac
FAKE_HELM
chmod +x "${TEST_TMP_DIR}/bin/helm"

# Each case: <ESO installed> <nico-prereqs API|absent> <expect ok|fail> <message>
cases=(
    "absent     absent  ok   -"
    "0.16.2     v1beta1 ok   -"
    "${_ESO_CHART_VERSION} v1 ok -"
    "${_ESO_CHART_VERSION} absent ok -"
    "0.10.0     v1beta1 fail cannot be upgraded directly"
    "pending    v1      fail 'pending-upgrade' state"
    "error      v1      fail unable to inspect the external-secrets"
    "0.17.0     v1beta1 fail Do not downgrade ESO"
)
for row in "${cases[@]}"; do
    read -r eso prereqs expect message <<< "${row}"
    : > "${TEST_LOG}"
    if output="$(
        ESO="${eso}" PREREQS="${prereqs}" TARGET="${_ESO_CHART_VERSION}" \
            PATH="${TEST_TMP_DIR}/bin:${PATH}" _reject_unstaged_eso_upgrade 2>&1
    )"; then
        result=ok
    else
        result=fail
    fi
    if [[ "${result}" != "${expect}" ]]; then
        echo "ESO=${eso} nico-prereqs=${prereqs}: expected ${expect}, got ${result}" >&2
        printf '%s\n' "${output}" >&2
        exit 1
    fi
    if [[ "${expect}" == fail ]] && ! grep -Fq -- "${message}" <<< "${output}"; then
        echo "ESO=${eso} nico-prereqs=${prereqs}: missing '${message}'" >&2
        printf '%s\n' "${output}" >&2
        exit 1
    fi
done

if ! guard_line="$(grep -nxF '_reject_unstaged_eso_upgrade' "${SETUP_SH}" | cut -d: -f1)"; then
    echo "setup.sh must invoke _reject_unstaged_eso_upgrade on its own line" >&2
    exit 1
fi
first_install_line="$(grep -nF 'helmfile sync -l name=postgres-operator' "${SETUP_SH}" | cut -d: -f1)"
if ! (( guard_line < first_install_line )); then
    echo "ESO staged-upgrade guard must run before installation phases" >&2
    exit 1
fi

echo "setup ESO staged-upgrade guard tests passed"
