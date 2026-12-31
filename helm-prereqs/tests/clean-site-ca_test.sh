#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# clean.sh keeps namespace cert-manager while it holds a supplied site-root (a
# Secret that cert-manager did not issue) or the Secret cannot be read, and
# deletes it otherwise. In a kept namespace it deletes the NICo REST CA copy.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT

CLEAN_SH="${SCRIPT_DIR}/../clean.sh"
section="$(awk '/^_DELETE_NS=\(/ { p = 1 } p { print } p && /^fi$/ { exit }' "${CLEAN_SH}")"
[[ "${section}" == *"_DELETE_NS+=(cert-manager)"* ]] ||
    { echo "could not extract the namespace cleanup from clean.sh" >&2; exit 1; }
printf 'set -euo pipefail\n%s\necho "namespaces ${_DELETE_NS[*]}"\n' \
    "${section}" > "${TEST_TMP_DIR}/namespaces.sh"

mkdir "${TEST_TMP_DIR}/bin"
cat > "${TEST_TMP_DIR}/bin/kubectl" <<'FAKE_KUBECTL'
#!/usr/bin/env bash
if [[ "$*" == 'delete secret ca-signing-secret -n cert-manager --ignore-not-found' ]]; then
    echo "deleted ca-signing-secret"
    exit
fi
[[ "$*" == 'get secret site-root -n cert-manager --ignore-not-found -o jsonpath={.metadata.name}/{.metadata.annotations.cert-manager\.io/certificate-name}' ]] ||
    { echo "unexpected kubectl $*" >&2; exit 2; }
case "${SITE_ROOT}" in
    generated) printf 'site-root/site-root' ;;
    supplied) printf 'site-root/' ;;
    absent) ;;
    error) echo "Unable to connect to the server" >&2; exit 1 ;;
esac
FAKE_KUBECTL
chmod +x "${TEST_TMP_DIR}/bin/kubectl"

# $1 state of Secret site-root, $2 whether clean.sh deletes namespace cert-manager.
check() {
    local got=no
    PATH="${TEST_TMP_DIR}/bin:${PATH}" SITE_ROOT="$1" \
        bash "${TEST_TMP_DIR}/namespaces.sh" > "${TEST_TMP_DIR}/out" 2>&1 ||
        { echo "$1: failed" >&2; cat "${TEST_TMP_DIR}/out" >&2; exit 1; }
    grep -q '^namespaces .*cert-manager' "${TEST_TMP_DIR}/out" && got=yes
    [[ "${got}" == "$2" ]] ||
        { echo "$1: deletes namespace cert-manager: ${got}, want $2" >&2; exit 1; }
    got=yes
    grep -q '^deleted ca-signing-secret$' "${TEST_TMP_DIR}/out" && got=no
    [[ "${got}" == "$2" ]] ||
        { echo "$1: ca-signing-secret not handled with its namespace" >&2; exit 1; }
}

check generated yes
check absent yes
check supplied no
check error no

echo "clean.sh site CA namespace tests passed"
