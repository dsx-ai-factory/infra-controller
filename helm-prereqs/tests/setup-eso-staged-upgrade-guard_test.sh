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
for fn in _version_lt _helm_list_any_status _nico_prereqs_manifest _records_eso_v1beta1 \
    _nico_prereqs_records_eso_v1beta1 _reject_unstaged_eso_upgrade; do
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

# Helm 4 has no --all flag, and Helm 3 hides pending releases without it, so
# the guards must name every status.
if [[ " $* " == *' --all '* ]]; then
    echo 'Error: unknown flag: --all' >&2
    exit 1
fi
statuses='--deployed --failed --pending --superseded --uninstalled --uninstalling'

case "$*" in
    "list ${statuses} -n external-secrets -o json --filter ^external-secrets\$")
        case "${ESO}" in
            error) exit 1 ;;
            absent) echo '[]' ;;
            pending) release external-secrets pending-upgrade "external-secrets-${TARGET}" ;;
            *) release external-secrets deployed "external-secrets-${ESO}" ;;
        esac
        ;;
    "list ${statuses} -n nico-system -o json --filter ^nico-prereqs\$")
        case "${PREREQS}" in
            absent) echo '[]' ;;
            *) release nico-prereqs deployed nico-prereqs-0.1.0 ;;
        esac
        ;;
    'get manifest nico-prereqs -n nico-system')
        printf -- '---\napiVersion: external-secrets.io/%s\nkind: ClusterSecretStore\n' "${PREREQS}"
        printf -- '---\nkind: Secret\ndata:\n  key: MANIFEST-SECRET-MARKER\n'
        ;;
    *)
        echo "unexpected helm call: $*" >&2
        exit 1
        ;;
esac
FAKE_HELM
chmod +x "${TEST_TMP_DIR}/bin/helm"

# A jq failure on the nico-prereqs status must not read as an absent release.
REAL_JQ="$(command -v jq)"
export REAL_JQ
cat > "${TEST_TMP_DIR}/bin/jq" <<'FAKE_JQ'
#!/usr/bin/env bash
input="$(cat)"
if [[ "${JQ_FAIL:-}" == nico-prereqs && "${input}" == *'"nico-prereqs"'* ]]; then
    echo "jq: simulated failure" >&2
    exit 2
fi
exec "${REAL_JQ}" "$@" <<< "${input}"
FAKE_JQ
chmod +x "${TEST_TMP_DIR}/bin/jq"

# Each case: <ESO installed> <nico-prereqs API|absent> <expect ok|fail> <message>
# A "!jq" suffix on the nico-prereqs API makes jq fail on that release's status.
cases=(
    "absent     absent  ok   -"
    "0.16.2     v1beta1 ok   -"
    "${_ESO_CHART_VERSION} v1 ok -"
    "${_ESO_CHART_VERSION} absent ok -"
    "0.10.0     v1beta1 fail cannot be upgraded directly"
    "pending    v1      fail 'pending-upgrade' state"
    "error      v1      fail unable to inspect the external-secrets"
    "0.17.0     v1beta1 fail Do not downgrade ESO"
    "0.17.0     v1beta1!jq fail could not parse the nico-prereqs"
)
for row in "${cases[@]}"; do
    read -r eso prereqs expect message <<< "${row}"
    jq_fail=""
    if [[ "${prereqs}" == *'!jq' ]]; then
        prereqs="${prereqs%'!jq'}"
        jq_fail=nico-prereqs
    fi
    : > "${TEST_LOG}"
    # Run traced, as --debug does: the manifest must never reach the trace.
    if output="$(
        exec 2>&1
        set -x
        ESO="${eso}" PREREQS="${prereqs}" TARGET="${_ESO_CHART_VERSION}" JQ_FAIL="${jq_fail}" \
            PATH="${TEST_TMP_DIR}/bin:${PATH}" _reject_unstaged_eso_upgrade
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
    if grep -Fq MANIFEST-SECRET-MARKER <<< "${output}"; then
        echo "ESO=${eso} nico-prereqs=${prereqs}: the nico-prereqs manifest leaked into xtrace" >&2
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
# The guard queries the cluster before preflight.sh checks the required tools.
tools_line="$(grep -nxF '_require_guard_tools' "${SETUP_SH}" | cut -d: -f1)"
if [[ -z "${tools_line}" ]] || ! (( tools_line < guard_line )); then
    echo "setup.sh must check kubectl, helm, and jq before the ESO staged-upgrade guard" >&2
    exit 1
fi
# A rejection must not reach the EXIT trap, which deletes legacy DPF objects
# and offers clean.sh although this run changed nothing.
trap_line="$(grep -nxF "trap '_on_failure' EXIT" "${SETUP_SH}" | cut -d: -f1)"
if ! (( guard_line < trap_line )); then
    echo "ESO staged-upgrade guard must run before the EXIT failure trap is registered" >&2
    exit 1
fi

echo "setup ESO staged-upgrade guard tests passed"
