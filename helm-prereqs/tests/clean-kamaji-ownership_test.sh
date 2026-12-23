#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLEAN_SH="${SCRIPT_DIR}/../clean.sh"
TEST_BASH="${BASH:-bash}"
TEST_TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TEST_TMP_DIR}"' EXIT
failures=0

mkdir -p "${TEST_TMP_DIR}/bin"
cat > "${TEST_TMP_DIR}/bin/kubectl" <<'KUBECTL_STUB'
#!/usr/bin/env bash
echo "kubectl $*" >> "${TEST_LOG}"
case "$*" in
    "get dpuclusters.provisioning.dpu.nvidia.com carbide-dpf-cluster "*)
        [[ "${TEST_DPU_CLUSTER}" != "unreadable" ]] || exit 1
        printf '%s' "${TEST_DPU_CLUSTER}" ;;
    "get namespace dpf-operator-system -o jsonpath="*) printf '%s' "${TEST_KAMAJI_LABEL}" ;;
    "get namespace dpf-operator-system") ;;
    "get crd -o name")
        printf 'customresourcedefinition.apiextensions.k8s.io/%s\n' \
            dpus.provisioning.dpu.nvidia.com tenantcontrolplanes.kamaji.clastix.io ;;
    "get clusterrole,clusterrolebinding -o name")
        printf 'clusterrole.rbac.authorization.k8s.io/%s\n' dpf-operator-manager kamaji-manager ;;
    "get pv -o json")
        if [[ -n "${TEST_PVS}" ]]; then cat "${TEST_PVS}"; else echo '{"items":[]}'; fi ;;
    "get nodes -o jsonpath="*) printf 'node-a' ;;
    "get pods -n kube-system -l nico-lpp-run="*) echo Succeeded ;;
    "logs nico-lpp-"*) cat "${TEST_SWEEP_LOG}" ;;
    "apply -f -")
        manifest="$(cat)"
        value_after() {
            printf '%s\n' "${manifest}" | awk -v key="    - name: $1" \
                '$0 == key { getline; sub(/^      value: "?/, ""); sub(/"$/, ""); print; exit }'
        }
        live_pvs="$(printf '%s\n' "${manifest}" | awk '$0 == "    - name: LIVE_PVS" { getline; on = 1; next }
            on && /^        / { sub(/^        /, ""); print; next } on { exit }')"
        script="$(printf '%s\n' "${manifest}" | awk '$0 == "    - |" { on = 1; next }
            $0 == "    resources:" { exit } on { sub(/^      /, ""); print }' \
            | sed "s#/host/#${TEST_HOST_DIR}/#g")"
        LIVE_PVS="${live_pvs}" STACK_NS="$(value_after STACK_NS)" \
            SNAPSHOT_TS="$(value_after SNAPSHOT_TS)" sh -c "${script}" > "${TEST_SWEEP_LOG}" ;;
    get*) exit 1 ;;
esac
KUBECTL_STUB
cat > "${TEST_TMP_DIR}/bin/helm" <<'HELM_STUB'
#!/usr/bin/env bash
echo "helm $*" >> "${TEST_LOG}"
case "$*" in
    "list -n dpf-operator-system "*)
        case "${TEST_KAMAJI_RELEASE}" in
            true) echo kamaji ;;
            unreadable) exit 1 ;;
        esac ;;
esac
HELM_STUB
cat > "${TEST_TMP_DIR}/bin/helmfile" <<'HELMFILE_STUB'
#!/usr/bin/env bash
echo "helmfile $*" >> "${TEST_LOG}"
HELMFILE_STUB
chmod +x "${TEST_TMP_DIR}/bin/"*

run_clean() {
    local name="$1" kubeconfig="$2" dpu_cluster="$3" label="$4" release="$5" host_dir="${6:-}"
    local pvs="" skip_sweep=true
    if [[ -n "${host_dir}" ]]; then
        pvs="${TEST_TMP_DIR}/pvs.json"
        skip_sweep=false
    fi
    TEST_LOG="${TEST_TMP_DIR}/${name}.log"
    : > "${TEST_LOG}"
    if ! env PATH="${TEST_TMP_DIR}/bin:${PATH}" TEST_LOG="${TEST_LOG}" \
        TEST_DPU_CLUSTER="${dpu_cluster}" TEST_KAMAJI_LABEL="${label}" \
        TEST_KAMAJI_RELEASE="${release}" SKIP_HOSTPATH_SWEEP="${skip_sweep}" \
        TEST_PVS="${pvs}" TEST_HOST_DIR="${host_dir}" \
        TEST_SWEEP_LOG="${TEST_TMP_DIR}/${name}.sweep" \
        LOCAL_PATH_DIR=/opt/local-path-provisioner \
        NICO_DPF_EXISTING_CLUSTER_KUBECONFIG="${kubeconfig}" \
        "${TEST_BASH}" "${CLEAN_SH}" > "${TEST_TMP_DIR}/${name}.out" 2>&1; then
        echo "FAIL ${name}: clean.sh failed: $(tail -n 3 "${TEST_TMP_DIR}/${name}.out")" >&2
        failures=$((failures + 1))
    fi
}

expect() {
    local name="$1" wanted="$2" what="$3" pattern="$4" found=false
    grep -qE -- "${pattern}" "${TEST_LOG}" && found=true
    if [[ "${found}" != "${wanted}" ]]; then
        echo "FAIL ${name}: ${what}: ${found}, expected ${wanted}" >&2
        failures=$((failures + 1))
    fi
}

for row in \
    "kamaji-site||kamaji||true|true|false" \
    "retry-after-dpucluster-is-gone|||helm-prereqs|true|true|false" \
    "failed-lookup-on-kamaji-site||unreadable|helm-prereqs|true|true|false" \
    "no-ownership-evidence||||false|false|false" \
    "failed-lookup||unreadable||false|false|false" \
    "unrelated-release||||true|false|true" \
    "existing-cluster||static|helm-prereqs|false|false|false" \
    "existing-cluster-unrelated-release||static||true|false|true" \
    "inconclusive-release-lookup||||unreadable|false|true" \
    "existing-cluster-inconclusive-release-lookup||static||unreadable|false|true" \
    "kubeconfig-set|/tmp/dpu.kubeconfig|kamaji|helm-prereqs|false|false|false"; do
    IFS='|' read -r name kubeconfig dpu_cluster label release owned keeps_namespace <<< "${row}"
    not_owned=true
    [[ "${owned}" == "true" ]] && not_owned=false
    deletes_namespace=true
    [[ "${keeps_namespace}" == "true" ]] && deletes_namespace=false

    run_clean "${name}" "${kubeconfig}" "${dpu_cluster}" "${label}" "${release}"
    expect "${name}" "${owned}" "deletes TenantControlPlanes" '^kubectl delete tenantcontrolplane --all -A'
    expect "${name}" "${owned}" "deletes DataStores" '^kubectl delete datastores\.kamaji\.clastix\.io --all -A'
    expect "${name}" "${owned}" "strips Kamaji finalizers" '^kubectl get tenantcontrolplanes -A'
    expect "${name}" "${owned}" "deletes Kamaji CRDs" '^kubectl delete .*tenantcontrolplanes\.kamaji\.clastix\.io'
    expect "${name}" "${owned}" "deletes Kamaji RBAC" '^kubectl delete .*kamaji-manager'
    expect "${name}" "${not_owned}" "excludes kamaji from helmfile destroy" '^helmfile destroy -l .*name!=kamaji'
    expect "${name}" "${deletes_namespace}" "deletes dpf-operator-system" '^kubectl delete ns .*dpf-operator-system'
    expect "${name}" true "deletes DPF CRDs" '^kubectl delete .*dpus\.provisioning\.dpu\.nvidia\.com'
done

expect_dir() {
    local name="$1" host_dir="$2" dir="$3" wanted="$4" found=false
    [[ -d "${host_dir}/${dir}" ]] && found=true
    if [[ "${found}" != "${wanted}" ]]; then
        echo "FAIL ${name}: ${dir} kept: ${found}, expected ${wanted}" >&2
        failures=$((failures + 1))
    fi
}

pv() {
    printf '{"metadata":{"name":"%s"},"spec":{"storageClassName":"local-path-persistent","claimRef":{"namespace":"%s"}},"status":{"phase":"%s"}}' "$@"
}
printf '{"items":[%s,%s,%s]}\n' \
    "$(pv pvc-dpf-released dpf-operator-system Released)" \
    "$(pv pvc-dpf-bound dpf-operator-system Bound)" \
    "$(pv pvc-nico-released nico-system Released)" > "${TEST_TMP_DIR}/pvs.json"

for row in \
    "storage-unrelated-release|true|true" \
    "storage-inconclusive-release-lookup|unreadable|true" \
    "storage-namespace-deleted|false|false"; do
    IFS='|' read -r name release keeps_namespace <<< "${row}"
    reclaims_dpf=true
    [[ "${keeps_namespace}" == "true" ]] && reclaims_dpf=false
    host_dir="${TEST_TMP_DIR}/${name}.host"
    for dir in pvc-dpf-released_dpf-operator-system_data pvc-dpf-orphan_dpf-operator-system_data \
        pvc-dpf-bound_dpf-operator-system_data pvc-nico-released_nico-system_data; do
        mkdir -p "${host_dir}/${dir}"
        touch -t 202001010000 "${host_dir}/${dir}"
    done

    run_clean "${name}" "" "" "" "${release}" "${host_dir}"
    expect "${name}" "${reclaims_dpf}" "reclaims the Released dpf-operator-system PV" '^kubectl (patch|delete) pv pvc-dpf-released( |$)'
    expect "${name}" false "reclaims the Bound dpf-operator-system PV" '^kubectl (patch|delete) pv pvc-dpf-bound( |$)'
    expect "${name}" true "reclaims the Released nico-system PV" '^kubectl (patch|delete) pv pvc-nico-released( |$)'
    expect_dir "${name}" "${host_dir}" pvc-dpf-released_dpf-operator-system_data "${keeps_namespace}"
    expect_dir "${name}" "${host_dir}" pvc-dpf-orphan_dpf-operator-system_data "${keeps_namespace}"
    expect_dir "${name}" "${host_dir}" pvc-dpf-bound_dpf-operator-system_data true
    expect_dir "${name}" "${host_dir}" pvc-nico-released_nico-system_data false
done

if (( failures > 0 )); then
    exit 1
fi
echo "clean.sh Kamaji ownership tests passed"
