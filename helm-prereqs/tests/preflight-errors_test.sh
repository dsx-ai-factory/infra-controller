#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFLIGHT_SH="${SCRIPT_DIR}/../preflight.sh"
SETUP_SH="${SCRIPT_DIR}/../setup.sh"
TEST_BASH="${BASH:-bash}"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT
failures=0

sed -n '/^# Output and prompts/,$p' "${PREFLIGHT_SH}" > "${TEST_TMP_DIR}/output.sh"

# Run the real output section with prepared check results. Its sourced path
# lets this test exercise the return status setup.sh receives without a cluster.
run_summary() {
    local sourced="$1" auto_yes="$2" ignore_errors="$3" error="$4" warning="$5" blocking="$6"
    (
        _SOURCED="${sourced}"
        AUTO_YES="${auto_yes}"
        IGNORE_PREFLIGHT_ERRORS="${ignore_errors}"
        _NICO_REST_ENABLED=false
        ERRORS=()
        WARNINGS=()
        BLOCKING_ERRORS=()
        [[ -n "${error}" ]] && ERRORS+=("${error}")
        [[ -n "${warning}" ]] && WARNINGS+=("${warning}")
        [[ -n "${blocking}" ]] && BLOCKING_ERRORS+=("${blocking}")
        # shellcheck disable=SC1091 # Generated from preflight.sh above.
        source "${TEST_TMP_DIR}/output.sh"
    )
}

check_summary() {
    local name="$1" expected_status="$2" expected_text="$3"
    shift 3
    local status=0 output
    output="$(run_summary "$@" 2>&1 <<< "${REPLY:-}")" || status=$?
    if [[ "${status}" != "${expected_status}" ]]; then
        echo "FAIL ${name}: status ${status}, expected ${expected_status}; output: ${output}" >&2
        failures=$((failures + 1))
    fi
    if [[ -n "${expected_text}" && "${output}" != *"${expected_text}"* ]]; then
        echo "FAIL ${name}: output missing '${expected_text}'; output: ${output}" >&2
        failures=$((failures + 1))
    fi
}

# Distinct result/precedence boundaries. Warnings remain promptable and -y
# handles their prompt; ordinary errors need the explicit override; blocking
# database errors retain precedence over that override.
check_summary "clean checks" 0 "Pre-flight OK" true false false "" "" ""
check_summary "warning with -y" 0 "Warnings noted — continuing" true true false "" "warning detail" ""
REPLY=n check_summary "warning declined" 1 "Aborted" true false false "" "warning detail" ""
check_summary "ordinary error default" 1 "pass --ignore-preflight-errors" true false false "ordinary detail" "" ""
check_summary "ordinary error with -y" 1 "Fix the errors above" true true false "ordinary detail" "" ""
check_summary "ordinary error override" 0 "Errors above ignored — continuing" true false true "ordinary detail" "" ""
check_summary "ordinary error override with -y" 0 "Errors above ignored — continuing" true true true "ordinary detail" "" ""
check_summary "blocking error with override" 1 "even with --ignore-preflight-errors" true true true "ordinary detail" "" "database detail"

# Direct execution exits on an ordinary error, while sourced execution returns
# failure to its caller (the caller checks that setup's pre-install path stops).
status=0
output="$("${TEST_BASH}" -c '
    _SOURCED=false AUTO_YES=true IGNORE_PREFLIGHT_ERRORS=false
    _NICO_REST_ENABLED=false
    ERRORS=("ordinary detail") WARNINGS=() BLOCKING_ERRORS=()
    source "$1"
' _ "${TEST_TMP_DIR}/output.sh" 2>&1)" || status=$?
if [[ "${status}" -ne 1 || "${output}" != *"Fix the errors above"* ]]; then
    echo "FAIL direct ordinary error: status ${status}, expected 1; output: ${output}" >&2
    failures=$((failures + 1))
fi

# Execute the standalone parser. An inherited variable alone must not enable
# the override; the explicit flag must enable it.
standalone_parser="$(awk '
    /^if ! \$\{_SOURCED\}; then$/ { printing = 1 }
    printing { print }
    printing && /^fi$/ { exit }
' "${PREFLIGHT_SH}")"
for row in "inherited-variable|false|" "explicit-flag|true|--ignore-preflight-errors"; do
    IFS='|' read -r name expected_value flag <<< "${row}"
    standalone_result="$("${TEST_BASH}" -c '
        IGNORE_PREFLIGHT_ERRORS=true
        _SOURCED=false
        INSTALL_DPF=true INSTALL_RMS=true SKIP_CORE=false SKIP_REST=false AUTO_YES=false
        standalone_parser="$1"
        shift
        eval "$standalone_parser"
        printf "%s" "$IGNORE_PREFLIGHT_ERRORS"
    ' _ "${standalone_parser}" ${flag:+"${flag}"})"
    if [[ "${standalone_result}" != "${expected_value}" ]]; then
        echo "FAIL standalone ${name}: override ${standalone_result}, expected ${expected_value}" >&2
        failures=$((failures + 1))
    fi
done

# A sourced preflight returns failure to its caller, while direct execution
# exits the process. Prove the caller can inspect the returned status and run
# subsequent code.
status=0
output="$("${TEST_BASH}" -c '
    _SOURCED=true AUTO_YES=false IGNORE_PREFLIGHT_ERRORS=false
    _NICO_REST_ENABLED=false
    ERRORS=("ordinary detail") WARNINGS=() BLOCKING_ERRORS=()
    source "$1"
    source_status=$?
    printf "source-status=%s caller-survived" "$source_status"
' _ "${TEST_TMP_DIR}/output.sh" 2>&1)" || status=$?
if [[ "${status}" -ne 0 || "${output}" != *"source-status=1 caller-survived"* ]]; then
    echo "FAIL sourced preflight did not return failure to a live caller: status ${status}; output: ${output}" >&2
    failures=$((failures + 1))
fi

# Run the actual setup prefix through its preflight source line in a temporary
# script directory. The stub preflight supplies the real output section with
# one ordinary error. The prefix requires kubectl, helm, and jq and runs the
# Flow manager and ESO upgrade guards before sourcing preflight, so the stubs
# report no Flow workload and no external-secrets or nico-prereqs release, and
# the real helmfile.yaml supplies the ESO chart version.
mkdir -p "${TEST_TMP_DIR}/setup/bin"
cp "${SCRIPT_DIR}/../helmfile.yaml" "${TEST_TMP_DIR}/setup/helmfile.yaml"
awk '
    { print }
    /source "\$\{SCRIPT_DIR\}\/preflight.sh"/ { exit }
' "${SETUP_SH}" > "${TEST_TMP_DIR}/setup/setup-prefix.sh"
cat >> "${TEST_TMP_DIR}/setup/setup-prefix.sh" <<'CALLER_MARKER'
printf 'install-reached\n' > "${TEST_INSTALL_MARKER}"
CALLER_MARKER
cat > "${TEST_TMP_DIR}/setup/preflight.sh" <<'PREFLIGHT_STUB'
_SOURCED=true
ERRORS=("ordinary detail")
WARNINGS=()
BLOCKING_ERRORS=()
_NICO_REST_ENABLED=false
source "${TEST_SUMMARY_FILE}"
PREFLIGHT_STUB
cat > "${TEST_TMP_DIR}/setup/bin/kubectl" <<'KUBECTL_STUB'
#!/usr/bin/env bash
if [[ "${1:-}" != "get" ]]; then
    echo "unexpected kubectl operation: $*" >&2
    exit 42
fi
exit 0
KUBECTL_STUB
cat > "${TEST_TMP_DIR}/setup/bin/helm" <<'HELM_STUB'
#!/usr/bin/env bash
if [[ "${1:-}" != "list" ]]; then
    echo "unexpected helm operation: $*" >&2
    exit 42
fi
printf '[]\n'
HELM_STUB
# Every query runs against the empty helm list, where each filter yields "".
cat > "${TEST_TMP_DIR}/setup/bin/jq" <<'JQ_STUB'
#!/usr/bin/env bash
cat >/dev/null
printf '\n'
JQ_STUB
chmod +x "${TEST_TMP_DIR}/setup/bin/kubectl" "${TEST_TMP_DIR}/setup/bin/helm" \
    "${TEST_TMP_DIR}/setup/bin/jq"
export TEST_SUMMARY_FILE="${TEST_TMP_DIR}/output.sh"
export TEST_INSTALL_MARKER="${TEST_TMP_DIR}/setup/install-reached"

for row in \
    "ordinary-error|1|false|-y" \
    "explicit-override|0|true|-y --ignore-preflight-errors"; do
    IFS='|' read -r name expected_status should_reach_install args <<< "${row}"
    status=0
    # shellcheck disable=SC2086 # args is a test row containing separate CLI flags.
    env -i PATH="${TEST_TMP_DIR}/setup/bin:/usr/bin:/bin" \
        TEST_SUMMARY_FILE="${TEST_SUMMARY_FILE}" \
        TEST_INSTALL_MARKER="${TEST_INSTALL_MARKER}" \
        "${TEST_BASH}" "${TEST_TMP_DIR}/setup/setup-prefix.sh" ${args} \
        --skip-core --skip-rest --skip-dpf --skip-rms \
        >"${TEST_TMP_DIR}/setup/${name}.out" 2>&1 || status=$?
    if [[ "${status}" != "${expected_status}" ]]; then
        echo "FAIL setup ${name}: status ${status}, expected ${expected_status}" >&2
        failures=$((failures + 1))
    fi
    if [[ "${should_reach_install}" == "true" && ! -e "${TEST_INSTALL_MARKER}" ]]; then
        echo "FAIL setup ${name}: override did not pass the preflight source gate" >&2
        failures=$((failures + 1))
    elif [[ "${should_reach_install}" == "false" && -e "${TEST_INSTALL_MARKER}" ]]; then
        echo "FAIL setup ${name}: setup reached installation after preflight failure" >&2
        failures=$((failures + 1))
    fi
    [[ -e "${TEST_INSTALL_MARKER}" ]] && rm -f "${TEST_INSTALL_MARKER}"
done

# NICO_CORE_IMAGE_NAME: the default and a legacy override name the Core image
# preflight checks, and a full image path is an error. Runs the real default,
# validation, and image-check code with the registry probe stubbed.
core_name_default="$(grep -F 'NICO_CORE_IMAGE_NAME="${NICO_CORE_IMAGE_NAME:-' "${PREFLIGHT_SH}" || true)"
core_name_validation="$(sed -n '/^# NICO_CORE_IMAGE_NAME is one repository path component/,/^fi$/p' "${PREFLIGHT_SH}")"
core_image_check="$(awk '
    /^_validate_nico_core_image_access\(\) \{$/ { printing = 1 }
    printing { print }
    printing && /^}$/ { exit }
' "${PREFLIGHT_SH}")"
for row in \
    "default||registry.example.com/nico/nico:core-tag|0" \
    "legacy-override|nvmetal-carbide|registry.example.com/nico/nvmetal-carbide:core-tag|0" \
    "full-image-path|registry.example.com/nico:v1|registry.example.com/nico/registry.example.com/nico:v1:core-tag|1"; do
    IFS='|' read -r name image_name expected_ref expected_errors <<< "${row}"
    core_image_result="$(env -u NICO_CORE_IMAGE_NAME ${image_name:+NICO_CORE_IMAGE_NAME="${image_name}"} "${TEST_BASH}" -c '
        set -eu
        ERRORS=() SKIP_CORE=false _CORE_VALUES_CFG=/nonexistent
        NICO_IMAGE_REGISTRY=registry.example.com/nico NICO_CORE_IMAGE_TAG=core-tag
        _validate_image_manifest_access() { printf "%s" "$1"; }
        eval "$1"; eval "$2"; eval "$3"
        _validate_nico_core_image_access
        printf "|%s" "${#ERRORS[@]}"
    ' _ "${core_name_default}" "${core_name_validation}" "${core_image_check}" 2>&1)" || true
    if [[ "${core_image_result}" != "${expected_ref}|${expected_errors}" ]]; then
        echo "FAIL Core image name ${name}: got '${core_image_result}', expected '${expected_ref}|${expected_errors}'" >&2
        failures=$((failures + 1))
    fi
done

dpf_mode_check="$(awk '
    /^_check_dpf_cluster_mode\(\) \{$/ { printing = 1 }
    printing { print }
    printing && /^}$/ { exit }
' "${PREFLIGHT_SH}")"
for row in \
    "kamaji-rerun||kamaji||0" \
    "existing-cluster-rerun|/tmp/dpu.kubeconfig|static|carbide-dpf-cluster-existing-kubeconfig|0" \
    "kamaji-to-existing-cluster|/tmp/dpu.kubeconfig|kamaji||1" \
    "existing-cluster-to-kamaji||static|carbide-dpf-cluster-existing-kubeconfig|1" \
    "existing-cluster-other-secret|/tmp/dpu.kubeconfig|static|other|1"; do
    IFS='|' read -r name kubeconfig installed_type installed_secret expected_blocking <<< "${row}"
    dpf_mode_result="$(NICO_DPF_EXISTING_CLUSTER_KUBECONFIG="${kubeconfig}" \
        TEST_INSTALLED="${installed_type}|${installed_secret}" "${TEST_BASH}" -c '
        set -eu
        ERRORS=() BLOCKING_ERRORS=()
        kubectl() { printf "%s" "${TEST_INSTALLED}"; }
        eval "$1"
        _check_dpf_cluster_mode
        printf "%s|%s" "${#BLOCKING_ERRORS[@]}" "${#ERRORS[@]}"
    ' _ "${dpf_mode_check}" 2>&1)" || true
    if [[ "${dpf_mode_result}" != "${expected_blocking}|0" ]]; then
        echo "FAIL DPU cluster mode ${name}: got '${dpf_mode_result}', expected '${expected_blocking}|0'" >&2
        failures=$((failures + 1))
    fi
done

for row in \
    "absent-crd|ok|0" \
    "unreadable-dpucluster|crd|1" \
    "unreachable-cluster|fail|1"; do
    IFS='|' read -r name crd_lookup expected_blocking <<< "${row}"
    dpf_mode_result="$(TEST_CRD="${crd_lookup}" "${TEST_BASH}" -c '
        set -eu
        ERRORS=() BLOCKING_ERRORS=()
        kubectl() {
            case "$*" in
                "get dpuclusters.provisioning.dpu.nvidia.com "*) return 1 ;;
                "get crd dpuclusters.provisioning.dpu.nvidia.com "*)
                    case "${TEST_CRD}" in
                        crd) echo customresourcedefinition.apiextensions.k8s.io/dpuclusters.provisioning.dpu.nvidia.com ;;
                        fail) return 1 ;;
                    esac ;;
            esac
        }
        eval "$1"
        _check_dpf_cluster_mode
        printf "%s|%s" "${#BLOCKING_ERRORS[@]}" "${#ERRORS[@]}"
    ' _ "${dpf_mode_check}" 2>&1)" || true
    if [[ "${dpf_mode_result}" != "${expected_blocking}|0" ]]; then
        echo "FAIL DPU cluster mode ${name}: got '${dpf_mode_result}', expected '${expected_blocking}|0'" >&2
        failures=$((failures + 1))
    fi
done

dpf_recheck="$(sed -n '/^_recheck_dpf_cluster_mode() {$/,/^}$/p' "${SETUP_SH}")"
recheck_status=0
"${TEST_BASH}" -c '
    set -eu
    kubectl() { return 1; }
    eval "$1"; eval "$2"
    _recheck_dpf_cluster_mode
' _ "${dpf_mode_check}" "${dpf_recheck}" > /dev/null 2>&1 || recheck_status=$?
if [[ "${recheck_status}" == 0 ]]; then
    echo "FAIL DPU cluster mode recheck: setup.sh must stop when it cannot read the DPUCluster" >&2
    failures=$((failures + 1))
fi
first_dpf_change="$(awk '
    /^if "\$\{INSTALL_DPF\}"; then$/ { in_dpf = 1 }
    in_dpf && /^    (_recheck_dpf_cluster_mode|helmfile |kubectl )/ { print $1; exit }
' "${SETUP_SH}")"
if [[ "${first_dpf_change}" != "_recheck_dpf_cluster_mode" ]]; then
    echo "FAIL DPU cluster mode recheck: setup.sh must recheck the mode before its first DPF change, found '${first_dpf_change}' first" >&2
    failures=$((failures + 1))
fi

dpf_vip_check="$(sed -n '/^# DPF DPU-cluster keepalived VIP must be a valid IPv4/,/^fi$/p' "${PREFLIGHT_SH}")"
for row in "kamaji-malformed-vip||not-an-ip|1" "kamaji-valid-vip||192.0.2.10|0" \
    "existing-cluster-leftover-vip|/tmp/dpu.kubeconfig|not-an-ip|0"; do
    IFS='|' read -r name kubeconfig vip expected_errors <<< "${row}"
    dpf_vip_result="$(NICO_DPF_EXISTING_CLUSTER_KUBECONFIG="${kubeconfig}" \
        NICO_DPF_DPU_CLUSTER_VIP="${vip}" "${TEST_BASH}" -c '
        set -eu
        ERRORS=() INSTALL_DPF=true
        _is_ipv4() { [[ "$1" == 192.0.2.10 ]]; }
        eval "$1"
        printf "%s" "${#ERRORS[@]}"
    ' _ "${dpf_vip_check}" 2>&1)" || true
    if [[ "${dpf_vip_result}" != "${expected_errors}" ]]; then
        echo "FAIL DPU cluster VIP ${name}: got '${dpf_vip_result}', expected '${expected_errors}'" >&2
        failures=$((failures + 1))
    fi
done

dpf_existing_check="$(awk '
    /^_dpf_existing_kubeconfig_error\(\) \{$/ || /^_check_dpf_existing_cluster\(\) \{$/ { printing = 1 }
    printing { print }
    printing && /^}$/ { printing = 0 }
' "${PREFLIGHT_SH}")"
dpf_secret_write="$(sed -n '/^_create_dpf_existing_cluster_secret_untraced() {$/,/^}$/p' "${SETUP_SH}")"
for row in \
    'embedded-token|{"clusters":[{"cluster":{"server":"https://192.0.2.20:6443","certificate-authority-data":"Y2E="}}],"users":[{"user":{"token":"t"}}]}|0|0|1' \
    'exec-plugin|{"clusters":[{"cluster":{"server":"https://192.0.2.20:6443","certificate-authority-data":"Y2E="}}],"users":[{"user":{"exec":{"command":"probe-me"}}}]}|1|0|0' \
    'token-file|{"clusters":[{"cluster":{"server":"https://192.0.2.20:6443","certificate-authority-data":"Y2E="}}],"users":[{"user":{"tokenFile":"/tmp/t"}}]}|1|0|0' \
    'not-a-kubeconfig|unreadable|1|0|0'; do
    IFS='|' read -r name config expected_blocking expected_errors expected_probes <<< "${row}"
    probe_log="${TEST_TMP_DIR}/${name}.probes"
    : > "${probe_log}"
    dpf_existing_result="$(TEST_CONFIG="${config}" TEST_PROBES="${probe_log}" "${TEST_BASH}" -c '
        set -eu
        ERRORS=() WARNINGS=() BLOCKING_ERRORS=()
        kubectl() {
            case "$*" in
                "config view "*) [[ "${TEST_CONFIG}" != unreadable ]] || return 1; printf "%s" "${TEST_CONFIG}" ;;
                *"auth can-i"*) echo probe >> "${TEST_PROBES}"; echo yes ;;
            esac
        }
        eval "$1"
        _check_dpf_existing_cluster /tmp/dpu.kubeconfig
        printf "%s|%s" "${#BLOCKING_ERRORS[@]}" "${#ERRORS[@]}"
    ' _ "${dpf_existing_check}" 2>&1)" || true
    probes="$(wc -l < "${probe_log}" | tr -d ' ')"
    if [[ "${dpf_existing_result}|${probes}" != "${expected_blocking}|${expected_errors}|${expected_probes}" ]]; then
        echo "FAIL existing DPU cluster kubeconfig ${name}: got '${dpf_existing_result}|${probes}', expected '${expected_blocking}|${expected_errors}|${expected_probes}'" >&2
        failures=$((failures + 1))
    fi
    write_log="${TEST_TMP_DIR}/${name}.writes"
    : > "${write_log}"
    secret_status=0
    TEST_CONFIG="${config}" TEST_WRITES="${write_log}" "${TEST_BASH}" -c '
        set -eu
        kubectl() {
            case "$*" in
                "config view "*"-o json") [[ "${TEST_CONFIG}" != unreadable ]] || return 1; printf "%s" "${TEST_CONFIG}" ;;
                "config view "*) printf "apiVersion: v1\n" ;;
                "get secret "*) ;;
                "create secret "*) echo "{}" ;;
                *) echo "kubectl $*" >> "${TEST_WRITES}" ;;
            esac
        }
        eval "$1"; eval "$2"
        _create_dpf_existing_cluster_secret_untraced /tmp/dpu.kubeconfig
    ' _ "${dpf_existing_check}" "${dpf_secret_write}" > /dev/null 2>&1 || secret_status=$?
    writes="$(wc -l < "${write_log}" | tr -d ' ')"
    expected_writes=1
    expected_secret_status=0
    if [[ "${expected_blocking}" == 1 ]]; then
        expected_writes=0
        expected_secret_status=1
    fi
    if [[ "${secret_status}|${writes}" != "${expected_secret_status}|${expected_writes}" ]]; then
        echo "FAIL existing DPU cluster Secret write ${name}: got status|writes '${secret_status}|${writes}', expected '${expected_secret_status}|${expected_writes}'" >&2
        failures=$((failures + 1))
    fi
done

if (( failures > 0 )); then
    exit 1
fi
echo "preflight error handling tests passed"
