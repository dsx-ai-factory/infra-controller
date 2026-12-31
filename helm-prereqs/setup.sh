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

# =============================================================================
# setup.sh — install the NICo prerequisite stack
#
# Tool requirements:
#   helmfile, helm, kubectl, jq, ssh-keygen, envsubst (gettext)
#   Core VIP preflight also requires python3 with PyYAML (unless --skip-core).
#   So does the default for NICO_DPF_COREDNS_UPSTREAM (unless --skip-dpf).
#   The default DPF image tag requires Python 3.11+ or the tomli package.
#   Core config checks for --skip-vault and --skip-dpf also need that TOML parser.
#
# Required environment:
#   KUBECONFIG            Optional only if the current kubectl context already
#                         points at the target cluster.
#   NICO_IMAGE_REGISTRY    Required unless both --skip-core and --skip-rest are
#                         used. Registry/repository prefix for NICo images,
#                         without http(s)://. Example: registry.example.com/nico
#   NICO_CORE_IMAGE_TAG    Required unless --skip-core is used.
#                         NICo Core tag. Example: v2025.12.30
#   NICO_REST_IMAGE_TAG    Required unless --skip-rest is used.
#                         NICo REST tag. Example: v1.0.4
#
# Optional environment:
#   NICO_CORE_IMAGE_NAME   NICo Core image name under NICO_IMAGE_REGISTRY.
#                          Default: nico (the image built by `make images`).
#                          Set to nvmetal-carbide for CI and NGC registries
#                          that still use the legacy name.
#   REGISTRY_PULL_SECRET   Registry password/API key. If unset, setup does not
#                          create image pull secrets; images must be public,
#                          preloaded, or use existing imagePullSecrets.
#   REGISTRY_PULL_USERNAME Username for generated pull secrets.
#                          Default: $oauthtoken
#   NICO_SITE_UUID          REST site UUID. Used only when REST is deployed.
#                          If unset, setup resolves it: prior install ConfigMap, existing site by name, else mints and seeds the site record.
#   NICO_MANAGE_DEFAULT_STORAGE_CLASS
#                          Whether setup annotates local-path as the default
#                          StorageClass. Default: true.
#   NICO_STORAGE_CLASS     StorageClass for Postgres and Vault data and audit PVCs.
#                          Default: local-path-persistent.
#   NICO_INSTALL_CONTOUR   Install Contour/Envoy after MetalLB. Default: false.
#   VAULT_NS               Vault namespace. Default: vault
#   CERT_MANAGER_NS        cert-manager namespace. Default: cert-manager
#   PREFLIGHT_CHECK_IMAGE  Image for preflight per-node checks.
#                          Default: busybox:1.36
#   NICO_INSTALL_DPF       Install DPF for managed-host DPUs. Default: true.
#   NICO_SKIP_DPF          Set to true to skip DPF, overriding NICO_INSTALL_DPF.
#                          --skip-dpf and --install-dpf override both variables;
#                          if both flags are supplied, the last one wins.
#                          Site controller hardware does not change the default.
#                          With DPF enabled, omitting the interface or VIP
#                          below is a preflight error.
#   NICO_DPF_SRC           Local doca-platform checkout to install the DPF
#                          operator chart from. Default: unset - the source is
#                          the pinned helm-prereqs/doca-platform commit: the git
#                          submodule in a git checkout of this repo, or a clone
#                          of the commit in helm-prereqs/doca-platform.pin when
#                          running from the packaged chart (both need git and
#                          network; on airgapped hosts, clone doca-platform at
#                          the pinned commit yourself and set this variable).
#   NICO_DPF_IMAGE_REPO    DPF operator image repository. Default the public NGC
#                          image nvcr.io/nvidia/doca/dpf-system. Point at your own
#                          registry (mirror or self-built) to match Core/REST.
#   NICO_DPF_IMAGE_TAG     DPF operator image tag. Defaults to the version in
#                          dpf-versions.toml, prefixed with v. Preflight
#                          checks the installed DPF version only for a tag on
#                          the release line of dpf-versions.toml. Phase 5b
#                          waits until a nonempty status.version matches
#                          status.targetVersion and, when the version and the
#                          tag both start with a release, is at or above the
#                          release in the tag. A reported prerelease of that
#                          release does not end the wait unless the tag
#                          carries the same prerelease. Start a custom tag
#                          with the vMAJOR.MINOR.PATCH of the image's plain
#                          build TAG.
#   NICO_DPF_IMAGE_PULL_SECRET
#                          Pull secret for the DPF/DOCA images. Unset by default —
#                          the GA nvidia/doca images are public and pull
#                          anonymously. Set for a private registry/mirror.
#   NICO_DPF_NGC_API_KEY   NGC API key for dpf-pull-secret + Argo helm repos.
#                          Default: $REGISTRY_PULL_SECRET
#   NICO_DPF_NICO_NGC_API_KEY
#                          NGC API key with access to NICo DPUService images
#                          (nico-pull-secret). Default: $NICO_DPF_NGC_API_KEY
#   NICO_DPF_K8S_API_VIP   Host-cluster API server address reachable from
#                          DPUs. Must be the DNS name on OpenShift
#                          (api.<cluster>.<domain>): it is baked into the
#                          dpu-agent bootstrap kubeconfig and OpenShift
#                          kube-apiserver serving certs carry no IP SAN for
#                          the VIP, so a bare IP fails the zero-trust TLS
#                          bootstrap. Default: the host from the cluster
#                          apiServerURL; if that lookup fails, the kubernetes
#                          Endpoints IP is used — a bare IP that fails the
#                          OpenShift TLS bootstrap, so set NICO_DPF_K8S_API_VIP
#                          to the API DNS name explicitly in that case.
#   NICO_DPF_K8S_API_PORT  Host-cluster API server port. Default: derived
#                          from the kubernetes Endpoints port; override when
#                          the DPU-facing API URL uses a different port.
#   NICO_DPF_BFB_REGISTRY_LB
#                          Address the DPU BMC fetches the BFB from
#                          (provisioningController.registry.loadBalancerAddress),
#                          including the HTTPS NodePort. Default:
#                          https://<first node IP>:<port from the
#                          bfb-registry-nodeport ConfigMap> — setup pins it to
#                          31913 when the ConfigMap does not exist and reuses
#                          an existing one's port, so firewall the ConfigMap's
#                          port, not just 31913.
#   NICO_DPF_COREDNS_UPSTREAM
#                          Override for the resolvers the DPU cluster CoreDNS
#                          forwards to: IP addresses separated by spaces or
#                          commas. Default:
#                          nico-dhcp.config.kea.hookParameters.nameservers from
#                          the core values file, read in every DPF run that
#                          does not set this override, also with --skip-core
#                          (needs python3 with PyYAML).
#                          CoreDNS spreads queries across all listed resolvers,
#                          so each one must serve the .forge zone.
#   NICO_DPF_DPU_INTERFACE Controller interface for the Kamaji keepalived VIP.
#                          REQUIRED when DPF install is enabled.
#   NICO_DPF_DPU_CLUSTER_VIP
#                          VIP the DPUs use to reach their control plane.
#                          REQUIRED when DPF install is enabled.
#   NICO_DPF_METALLB_POOL  MetalLB address pool that advertises the DPU cluster
#                          VIP. Optional — skip when the VIP is already routable.
#   NICO_DPF_CP_LABEL_VALUE
#                          Value of the node-role.kubernetes.io/control-plane
#                          label on this cluster's control-plane nodes.
#                          Default: "" (the kubeadm convention); set to "true"
#                          on distributions that label with a value.
#   NICO_DPF_BMC_ROOT_PASSWORD
#                          Site-wide BMC root password used to seed a
#                          setup-managed version-0 credential Secret before
#                          the single Core rollout. Optional when installing
#                          DPF and Core; rejected if either is skipped.
#                          In local_first or backend mode, the credential can
#                          be set after installation and before provisioning.
#                          See the DPF section in helm-prereqs/README.md.
#   NICO_DPF_DPU_AGENT_CHART_VERSION
#                          Helm chart version for nico-dpu-agent. Defaults to the
#                          version baked into the carbide-api binary at build time
#                          (CARBIDE_BUILD_HELM_VERSION). Set this when testing a
#                          dev/PR image whose chart version was never published to
#                          the registry — point it at the latest published version
#                          (e.g. the most recent main build tag).
#   NICO_DPF_FMDS_CHART_VERSION
#                          Same override for the nico-fmds chart.
#   NICO_DPF_DHCP_SERVER_CHART_VERSION
#                          Same override for the nico-dhcp-server chart.
#   NICO_DPF_OTEL_CHART_VERSION
#                          Same override for the nico-otelcol chart.
#   NICO_SKIP_RMS          Skip the NVIDIA Rack Manager Service (rack-manager
#                          chart, phase 5c), which installs by DEFAULT.
#                          Same as --skip-rms. (NICO_INSTALL_RMS=false honored too.)
#   NICO_SKIP_VAULT        Skip HashiCorp Vault (phases 3 and 4, the Vault
#                          resources of nico-prereqs, and nico-api's Vault
#                          client), which installs by DEFAULT. Certificates
#                          are then issued by the cert-manager site-issuer and
#                          credentials must live in Postgres ([secrets] in the
#                          site config); preflight checks the Core values.
#                          Never uninstalls a running Vault.
#                          Same as --skip-vault. (NICO_INSTALL_VAULT=false honored too.)
#   NICO_RMS_CHART         Local rack-manager chart path (directory or .tgz),
#                          e.g. your own nv-rms checkout's helm/ dir. Default:
#                          unset - the chart comes from the helm-prereqs/nv-rms
#                          git submodule, pinned by this repo (initialized
#                          automatically when git and network are available;
#                          on airgapped hosts, clone nv-rms yourself and set
#                          this variable).
#   NICO_RMS_IMAGE_REPO    RMS API server image repository. Default: the NGC
#                          rms-dev image, nvcr.io/0837451325059433/rms-dev/rms-api
#                          (still entitlement-gated; point at your mirror
#                          otherwise).
#   NICO_RMS_IMAGE_TAG     RMS API server image tag (git-describe style, e.g.
#                          v0.8.0). REQUIRED when RMS install is enabled — the
#                          chart hard-fails at render without a tag.
#   NICO_RMS_NGC_API_KEY   NGC API key for the rms-pull-secret. Required with
#                          the default (entitlement-gated) image repo.
#                          Default: $REGISTRY_PULL_SECRET
#   NICO_KMIP_CLIENT_DIR   Directory holding ca.pem, client.pem, and client.key
#                          for the opt-in KMIP KEK provider. When set, setup
#                          creates or updates Secret nico-system/nico-kmip-client
#                          from those files once the Core deployment is
#                          confirmed, before Phase 6 installs it, for nico-api
#                          to mount through extraVolumes; see README.md →
#                          "Opting in to the KMIP KEK provider". Rejected with
#                          --skip-core.
#
# Usage:
#   export KUBECONFIG=/path/to/kubeconfig
#   export NICO_IMAGE_REGISTRY=<registry>    # unless using --skip-core --skip-rest
#   export NICO_CORE_IMAGE_TAG=<tag>       # unless using --skip-core
#   export NICO_REST_IMAGE_TAG=<tag>       # unless using --skip-rest
#   export REGISTRY_PULL_SECRET=<secret>  # optional
#   ./setup.sh                          # prompts before deploying NICo Core and NICo REST
#   ./setup.sh -y                       # accept routine prompts; failed preflight checks still stop setup
#   ./setup.sh -y --ignore-preflight-errors  # explicitly bypass ordinary preflight errors (database safety checks still stop setup)
#   ./setup.sh --skip-core              # skip Phase 6 NICo Core (print command, deploy manually)
#   ./setup.sh --skip-rest              # skip Phase 7 NICo REST entirely (no repo needed)
#   ./setup.sh --skip-rms               # skip the Rack Manager Service (installed by default otherwise)
#   ./setup.sh --skip-core --skip-rest  # fully non-interactive infra-only run
#   ./setup.sh --core-values /path/to/values.yaml      # use site-specific values for Phase 6
#   ./setup.sh --flow-values /path/to/flow.yaml        # use site-specific NICo Flow values for Phase 7h
#   ./setup.sh --metallb-config /path/to/metallb.yaml  # use site-specific MetalLB config (file or kustomize dir)
#   ./setup.sh --install-contour      # install optional Contour/Envoy Ingress controller
#   ./setup.sh --site-overlay /path/to/kustomize-dir   # kubectl apply -k after Phase 6 (NTP services, etc.)
#   ./setup.sh --skip-dpf               # skip DPF DPU provisioning (installed by default otherwise)
#   ./setup.sh --skip-vault             # install without HashiCorp Vault (cert-manager PKI, Postgres credential store)
#   ./setup.sh --install-vault          # install Vault (the default); overrides NICO_SKIP_VAULT=true in the environment
#   ./setup.sh --with-observability     # also install the local monitoring stack (Loki, Tempo,
#                                       #   OTEL collector, Prometheus, Grafana) after Core —
#                                       #   see helm-prereqs/observability/README.md; can also be
#                                       #   run standalone/later: observability/install-observability.sh
#   ./setup.sh --debug                  # enable bash -x trace (or run: bash -x ./setup.sh)
#
# Notes:
#   - --core-values supplies site-specific NICo Core Helm values.
#   - --flow-values supplies site-specific NICo Flow Helm values. Flow
#     overrides made outside setup.sh are reset on every run unless they
#     are in this file. The file must not set namespaceOverride: setup.sh
#     and the site-agent address Flow in the flow namespace.
#   - --metallb-config supplies site-specific MetalLB resources.
#   - --debug enables shell tracing and may print secrets; avoid it when
#     REGISTRY_PULL_SECRET is set unless logs are protected.
# =============================================================================
set -euo pipefail

# Keep the password in this shell only. It is setup input, not runtime
# configuration, and must not be inherited by any child process. Disable
# xtrace while capturing it so `bash -x` cannot print the plaintext.
# This script handles credentials in several later functions, whose local
# variables would also be exported under allexport. Keep it disabled for the
# entire setup process rather than restoring it after this initial capture.
if [[ "$-" == *a* ]]; then
    set +a
fi
_BMC_V0_CAPTURE_RESTORE_XTRACE=false
if [[ "$-" == *x* ]]; then
    set +x
    _BMC_V0_CAPTURE_RESTORE_XTRACE=true
fi
_BMC_V0_BOOTSTRAP_PASSWORD="${NICO_DPF_BMC_ROOT_PASSWORD:-}"
unset NICO_DPF_BMC_ROOT_PASSWORD
if "${_BMC_V0_CAPTURE_RESTORE_XTRACE}"; then
    set -x
fi
unset _BMC_V0_CAPTURE_RESTORE_XTRACE

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${SCRIPT_DIR}"

AUTO_YES=false
IGNORE_PREFLIGHT_ERRORS=false
SKIP_CORE=false
SKIP_REST=false
# DPF provisions managed-host DPUs and installs by default. The presence
# of DPUs on the site controllers does not affect this selection.
INSTALL_DPF="${NICO_INSTALL_DPF:-true}"
[[ "${NICO_SKIP_DPF:-false}" == "true" ]] && INSTALL_DPF=false
# RMS (Rack Manager Service) installs by DEFAULT, mirroring DPF. Opt out with
# --skip-rms or NICO_SKIP_RMS=true (e.g. sites without rack management, or an
# externally managed RMS). NICO_INSTALL_RMS=false is honored too.
INSTALL_RMS="${NICO_INSTALL_RMS:-true}"
[[ "${NICO_SKIP_RMS:-false}" == "true" ]] && INSTALL_RMS=false
# HashiCorp Vault installs by DEFAULT. Opt out with --skip-vault or
# NICO_SKIP_VAULT=true for a site whose credentials live in Postgres and whose
# certificates come from the cert-manager site-issuer. This is an explicit
# choice that preflight validates against the Core values, never inferred,
# and it never uninstalls a running Vault. NICO_INSTALL_VAULT=false is
# honored too.
INSTALL_VAULT="${NICO_INSTALL_VAULT:-true}"
[[ "${NICO_SKIP_VAULT:-false}" == "true" ]] && INSTALL_VAULT=false
WITH_OBSERVABILITY="${WITH_OBSERVABILITY:-false}"
INSTALL_CONTOUR="${NICO_INSTALL_CONTOUR:-false}"
CORE_VALUES=""
FLOW_VALUES=""
METALLB_CONFIG=""
SITE_OVERLAY=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        -y)             AUTO_YES=true  ;;
        --ignore-preflight-errors) IGNORE_PREFLIGHT_ERRORS=true ;;
        --skip-core)    SKIP_CORE=true ;;
        --skip-rest)    SKIP_REST=true ;;
        --install-dpf)  INSTALL_DPF=true ;;   # explicit; DPF is the default
        --skip-dpf)     INSTALL_DPF=false ;;
        --install-rms)  INSTALL_RMS=true ;;   # explicit; RMS is the default
        --skip-rms)     INSTALL_RMS=false ;;
        --install-vault) INSTALL_VAULT=true ;; # explicit; Vault is the default
        --skip-vault)   INSTALL_VAULT=false ;;
        --with-observability) WITH_OBSERVABILITY=true ;;
        --install-contour) INSTALL_CONTOUR=true ;;
        --debug)        set -x         ;;
        --core-values)
            [[ -z "${2:-}" ]] && { echo "Error: --core-values requires a file path"; exit 1; }
            CORE_VALUES="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
            [[ ! -f "${CORE_VALUES}" ]] && { echo "Error: --core-values file not found: $2"; exit 1; }
            shift ;;
        --flow-values)
            [[ -z "${2:-}" ]] && { echo "Error: --flow-values requires a file path"; exit 1; }
            FLOW_VALUES="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
            [[ ! -f "${FLOW_VALUES}" ]] && { echo "Error: --flow-values file not found: $2"; exit 1; }
            shift ;;
        --metallb-config)
            [[ -z "${2:-}" ]] && { echo "Error: --metallb-config requires a file or directory path"; exit 1; }
            METALLB_CONFIG="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
            [[ ! -e "${METALLB_CONFIG}" ]] && { echo "Error: --metallb-config path not found: $2"; exit 1; }
            shift ;;
        --site-overlay)
            [[ -z "${2:-}" ]] && { echo "Error: --site-overlay requires a kustomize directory path"; exit 1; }
            SITE_OVERLAY="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
            [[ ! -d "${SITE_OVERLAY}" ]] && { echo "Error: --site-overlay directory not found: $2"; exit 1; }
            shift ;;
        *) echo "Usage: $0 [-y] [--ignore-preflight-errors] [--skip-core] [--skip-rest] [--skip-dpf] [--skip-rms] [--skip-vault] [--with-observability] [--install-contour] [--core-values <file>] [--flow-values <file>] [--metallb-config <file-or-dir>] [--site-overlay <dir>] [--debug]"; exit 1 ;;
    esac
    shift
done

# ---------------------------------------------------------------------------
# Pre-flight checks — env vars, tools, config files. Resolves NICO_REST_DIR
# (in-tree rest-api/) and NICO_REST_HELM_DIR (in-tree helm/rest/). Failed checks
# stop setup unless --ignore-preflight-errors permits them; database safety
# checks always stop setup.
# ---------------------------------------------------------------------------
export AUTO_YES IGNORE_PREFLIGHT_ERRORS SKIP_CORE SKIP_REST INSTALL_DPF INSTALL_RMS INSTALL_VAULT
# Validate INSTALL_DPF BEFORE sourcing preflight — preflight gates its DPF
# checks on INSTALL_DPF==true, so a garbage NICO_INSTALL_DPF would otherwise
# silently skip those checks before erroring here.
case "${INSTALL_DPF}" in
    true|false) ;;
    *) echo "Error: NICO_INSTALL_DPF must be true or false (got '${INSTALL_DPF}')"; exit 1 ;;
esac
case "${INSTALL_RMS}" in
    true|false) ;;
    *) echo "Error: NICO_INSTALL_RMS must be true or false (got '${INSTALL_RMS}')"; exit 1 ;;
esac
# Validate INSTALL_VAULT BEFORE sourcing preflight for the same reason:
# preflight runs its Vault-free Core values checks only when INSTALL_VAULT is
# exactly false. NICO_SKIP_VAULT is checked too, because a misspelt value
# ("yes") would otherwise silently install Vault.
case "${INSTALL_VAULT}" in
    true|false) ;;
    *) echo "Error: NICO_INSTALL_VAULT must be true or false (got '${INSTALL_VAULT}')"; exit 1 ;;
esac
case "${NICO_SKIP_VAULT:-false}" in
    true|false) ;;
    *) echo "Error: NICO_SKIP_VAULT must be true or false (got '${NICO_SKIP_VAULT}')"; exit 1 ;;
esac
case "${INSTALL_CONTOUR}" in
    true|false) ;;
    *) echo "Error: NICO_INSTALL_CONTOUR must be true or false (got '${INSTALL_CONTOUR}')"; exit 1 ;;
esac

# `--debug` or `bash -x` may have enabled xtrace since the early capture.
# Keep validation from expanding the password into the trace.
_BMC_V0_VALIDATE_RESTORE_XTRACE=false
if [[ "$-" == *x* ]]; then
    set +x
    _BMC_V0_VALIDATE_RESTORE_XTRACE=true
fi
if ! "${INSTALL_DPF}" && [[ -n "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
    echo "Error: NICO_DPF_BMC_ROOT_PASSWORD cannot be used with --skip-dpf." >&2
    echo "  Unset the variable or install DPF." >&2
    exit 1
fi
if "${SKIP_CORE}" && [[ -n "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
    echo "Error: NICO_DPF_BMC_ROOT_PASSWORD cannot be used with --skip-core." >&2
    echo "  Unset the variable or install NICo Core." >&2
    exit 1
fi
if "${_BMC_V0_VALIDATE_RESTORE_XTRACE}"; then
    set -x
fi
unset _BMC_V0_VALIDATE_RESTORE_XTRACE

# The KMIP client Secret exists only for the Core deployment of this run.
if "${SKIP_CORE}" && [[ -n "${NICO_KMIP_CLIENT_DIR:-}" ]]; then
    echo "Error: NICO_KMIP_CLIENT_DIR cannot be used with --skip-core." >&2
    echo "  Unset the variable or install NICo Core." >&2
    exit 1
fi

# Reject the retired DPF source knobs, but only when DPF is being installed so
# a stale env file does not abort a --skip-dpf run.
_reject_retired_dpf_vars() {
    local _v
    [[ "${INSTALL_DPF}" == "true" ]] || return 0
    for _v in NICO_DPF_VERSION NICO_DPF_SRC_DIR; do
        if [[ -n "${!_v:-}" ]]; then
            echo "Error: ${_v} is retired - the DPF source is the pinned helm-prereqs/doca-platform submodule."
            echo "  → Set NICO_DPF_SRC for a local checkout, NICO_DPF_IMAGE_TAG for the image tag."
            return 1
        fi
    done
}
_reject_retired_dpf_vars

# The upgrade guards below query the cluster before preflight.sh checks the
# required tools, so fail with a clear message instead of a bare
# "command not found" or, under a conditional, a misread empty result.
_require_guard_tools() {
    local _tool _missing=""
    for _tool in kubectl helm jq; do
        command -v "${_tool}" &>/dev/null || _missing="${_missing:+${_missing}, }${_tool}"
    done
    if [[ -n "${_missing}" ]]; then
        echo "ERROR: required tools not found in PATH: ${_missing}. Install them before running setup.sh." >&2
        return 1
    fi
}
_require_guard_tools

# The predecessor Flow chart bundled PSM and NSM in the Flow Deployment. This
# release does not provide an automatic migration for those workloads. Stop
# before preflight creates temporary check Pods or any installation phase can
# remove prerequisites the legacy managers still use.
_reject_bundled_flow_manager_upgrade() {
    local container_names
    local container_name
    local manager_containers
    local rollout_state
    local generation observed_generation desired_replicas updated_replicas
    local ready_replicas available_replicas total_replicas
    local pod_rows
    local pod_name pod_phase pod_containers pod_container
    local manager_pods

    if ! container_names="$(
        kubectl get deployment flow -n flow --ignore-not-found \
            -o jsonpath='{range .spec.template.spec.containers[*]}{.name}{"\n"}{end}'
    )"; then
        echo "ERROR: unable to inspect flow/flow for bundled manager containers; refusing to continue." >&2
        return 1
    fi

    manager_containers=""
    while IFS= read -r container_name; do
        case "${container_name}" in
            psm|nsm)
                manager_containers="${manager_containers:+${manager_containers}, }${container_name}"
                ;;
        esac
    done <<< "${container_names}"
    if [[ -n "${manager_containers}" ]]; then
        echo "ERROR: automatic upgrade from a Flow deployment that bundles ${manager_containers} is unsupported." >&2
        echo "Preserve the existing release, or handle its dependencies and upgrade only the flow Helm release to the Flow-only chart before rerunning setup.sh." >&2
        return 1
    fi

    # A failed manual Helm upgrade can update the Deployment template while an
    # old PSM/NSM Pod remains active. Require a completed rollout before shared
    # prerequisites or credentials can be changed.
    if [[ -n "${container_names}" ]]; then
        if ! rollout_state="$(
            kubectl get deployment flow -n flow \
                -o jsonpath='{.metadata.generation}{"|"}{.status.observedGeneration}{"|"}{.spec.replicas}{"|"}{.status.updatedReplicas}{"|"}{.status.readyReplicas}{"|"}{.status.availableReplicas}{"|"}{.status.replicas}'
        )"; then
            echo "ERROR: unable to inspect flow/flow rollout status; refusing to continue." >&2
            return 1
        fi
        IFS='|' read -r generation observed_generation desired_replicas \
            updated_replicas ready_replicas available_replicas total_replicas \
            <<< "${rollout_state}"
        updated_replicas="${updated_replicas:-0}"
        ready_replicas="${ready_replicas:-0}"
        available_replicas="${available_replicas:-0}"
        total_replicas="${total_replicas:-0}"
        if [[ -z "${generation}" || -z "${observed_generation}" || \
              -z "${desired_replicas}" || \
              "${observed_generation}" != "${generation}" || \
              "${updated_replicas}" != "${desired_replicas}" || \
              "${ready_replicas}" != "${desired_replicas}" || \
              "${available_replicas}" != "${desired_replicas}" || \
              "${total_replicas}" != "${desired_replicas}" ]]; then
            echo "ERROR: flow/flow rollout is incomplete; old manager Pods may still be running." >&2
            echo "Complete or roll back the Flow-only Helm upgrade before rerunning setup.sh." >&2
            return 1
        fi
    fi

    if ! pod_rows="$(
        kubectl get pods -n flow -l app=flow --ignore-not-found \
            -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.status.phase}{"\t"}{range .spec.containers[*]}{.name}{" "}{end}{"\n"}{end}'
    )"; then
        echo "ERROR: unable to inspect active Flow Pods for bundled manager containers; refusing to continue." >&2
        return 1
    fi
    manager_pods=""
    while IFS=$'\t' read -r pod_name pod_phase pod_containers; do
        [[ -z "${pod_name}" ]] && continue
        case "${pod_phase}" in
            Succeeded|Failed) continue ;;
        esac
        for pod_container in ${pod_containers}; do
            case "${pod_container}" in
                psm|nsm)
                    manager_pods="${manager_pods:+${manager_pods}, }${pod_name}/${pod_container}"
                    ;;
            esac
        done
    done <<< "${pod_rows}"
    if [[ -n "${manager_pods}" ]]; then
        echo "ERROR: active Flow Pods still contain bundled managers: ${manager_pods}." >&2
        echo "Complete or roll back the Flow-only Helm upgrade before rerunning setup.sh." >&2
        return 1
    fi
}

_reject_bundled_flow_manager_upgrade

# Succeeds when version $1 is lower than $2, comparing <major>.<minor>.<patch>
# only: a leading "v" and any "-<suffix>" or "+<build>" are ignored.
_version_lt() {
    local _a="${1#v}" _b="${2#v}"
    local -a _av _bv
    local _i
    IFS=. read -r -a _av <<< "${_a%%[-+]*}"
    IFS=. read -r -a _bv <<< "${_b%%[-+]*}"
    for _i in 0 1 2; do
        (( 10#${_av[_i]:-0} < 10#${_bv[_i]:-0} )) && return 0
        (( 10#${_av[_i]:-0} > 10#${_bv[_i]:-0} )) && return 1
    done
    return 1
}

# External Secrets Operator stops serving external-secrets.io/v1beta1 after
# 0.16.2. The nico-prereqs release manifest of an older install records its
# ClusterSecretStore and ClusterExternalSecret objects as v1beta1, and Helm
# cannot build that manifest once the API server no longer serves v1beta1, so
# phase 5 would fail after the ESO upgrade. ESO 0.16.2 serves both versions;
# phase 5 re-syncs nico-prereqs to v1 before upgrading ESO past it.
# Read from helmfile.yaml so this check and the release stay on one version.
# Match the release by name, so a reordered block fails instead of picking up
# another release's version.
_ESO_STAGING_VERSION="0.16.2"
_ESO_CHART_VERSION=$(awk '
    /^releases:/ { in_releases = 1; next }
    in_releases && /^[[:space:]]*- name:/ { in_eso = ($3 == "external-secrets"); next }
    in_eso && /^[[:space:]]*version:/ { gsub(/["\047]/, "", $2); print $2; exit }
' "${SCRIPT_DIR}/helmfile.yaml")
if [[ -z "${_ESO_CHART_VERSION}" ]]; then
    echo "ERROR: could not read the external-secrets release version from helmfile.yaml" >&2
    exit 1
fi

# Prints the nico-prereqs release manifest, or nothing when the release does
# not exist. Fails when the release cannot be read or has a pending operation.
_nico_prereqs_manifest() {
    local _json _status
    if ! _json=$(helm list -n nico-system --all -o json --filter '^nico-prereqs$'); then
        echo "ERROR: could not list releases in nico-system; fix cluster access and rerun" >&2
        return 1
    fi
    if ! _status=$(jq -r '.[0].status // ""' <<< "${_json}"); then
        echo "ERROR: could not parse the nico-prereqs Helm release status" >&2
        return 1
    fi
    [[ -n "${_status}" ]] || return 0
    if [[ "${_status}" == pending-* ]]; then
        echo "ERROR: nico-prereqs is in '${_status}' state; resolve the pending Helm operation (e.g. 'helm rollback nico-prereqs -n nico-system') and rerun" >&2
        return 1
    fi
    if ! helm get manifest nico-prereqs -n nico-system; then
        echo "ERROR: could not read the nico-prereqs release manifest; fix cluster access and rerun" >&2
        return 1
    fi
}

_records_eso_v1beta1() {
    grep -q '^apiVersion: external-secrets\.io/v1beta1$' <<< "$1"
}

# Returns 0 when nico-prereqs records external-secrets.io/v1beta1 objects, 1
# when it does not or is absent, and 2 when its manifest cannot be read. The
# manifest carries the SSH private key and the Vault token, so the read and the
# check run with xtrace off even when setup runs with --debug.
_nico_prereqs_records_eso_v1beta1() {
    local _restore_xtrace=false _rc=1 _manifest
    if [[ "$-" == *x* ]]; then
        set +x
        _restore_xtrace=true
    fi
    if ! _manifest=$(_nico_prereqs_manifest); then
        _rc=2
    elif _records_eso_v1beta1 "${_manifest}"; then
        _rc=0
    fi
    _manifest=""
    if "${_restore_xtrace}"; then
        set -x
    fi
    return "${_rc}"
}

_reject_unstaged_eso_upgrade() {
    local _helm_out _installed _status _records_rc=0
    if ! _helm_out=$(helm list -n external-secrets --all -o json --filter '^external-secrets$'); then
        echo "ERROR: unable to inspect the external-secrets Helm release; exiting." >&2
        return 1
    fi
    if ! _status=$(jq -r '.[0].status // ""' <<< "${_helm_out}") || \
       ! _installed=$(jq -r '.[0].chart // "" | sub("^external-secrets-"; "")' <<< "${_helm_out}"); then
        echo "ERROR: could not parse the external-secrets Helm release; exiting." >&2
        return 1
    fi

    # Fresh install
    [[ -n "${_status}" ]] || return 0

    # A pending revision reports its target chart, not the running one.
    if [[ "${_status}" == pending-* ]]; then
        echo "ERROR: external-secrets is in '${_status}' state; resolve the pending Helm operation (e.g. 'helm rollback external-secrets -n external-secrets') and rerun" >&2
        return 1
    fi

    # Upgrade verification
    if _version_lt "${_installed}" "${_ESO_STAGING_VERSION}" && \
       _version_lt "${_ESO_STAGING_VERSION}" "${_ESO_CHART_VERSION}"; then
        echo "ERROR: external-secrets ${_installed} cannot be upgraded directly to ${_ESO_CHART_VERSION}." >&2
        echo "  ESO ${_ESO_CHART_VERSION} no longer serves external-secrets.io/v1beta1, which the nico-prereqs" >&2
        echo "  release still records, so Helm could not upgrade nico-prereqs afterwards." >&2
        echo "  Fix: Upgrade ESO to ${_ESO_STAGING_VERSION}, which serves both v1beta1 and v1:" >&2
        echo "         1) helm upgrade external-secrets external-secrets --repo https://charts.external-secrets.io \\" >&2
        echo "          --version ${_ESO_STAGING_VERSION} -n external-secrets --reset-then-reuse-values --wait --timeout 10m" >&2
        echo "         2) Rerun setup.sh: phase 5 moves nico-prereqs to v1 before upgrading ESO to ${_ESO_CHART_VERSION}." >&2
        return 1
    fi

    # ESO already stopped serving v1beta1: phase 5 cannot re-sync nico-prereqs.
    if _version_lt "${_ESO_STAGING_VERSION}" "${_installed}"; then
        _nico_prereqs_records_eso_v1beta1 || _records_rc=$?
        (( _records_rc != 2 )) || return 1
        if (( _records_rc == 0 )); then
            echo "ERROR: external-secrets ${_installed} no longer serves external-secrets.io/v1beta1, but the" >&2
            echo "  nico-prereqs release still records v1beta1 objects, so Helm cannot upgrade it." >&2
            echo "  Do not downgrade ESO. Rewrite the recorded API versions in the nico-prereqs release as" >&2
            echo "  described in helm-prereqs/README.md (\"ESO already past 0.16.2\"), then rerun setup.sh." >&2
            return 1
        fi
    fi
}

# Runs before preflight and before the EXIT trap is registered, so a rejected
# upgrade leaves the cluster untouched and never offers cleanup.
_reject_unstaged_eso_upgrade

# shellcheck source=preflight.sh
source "${SCRIPT_DIR}/preflight.sh"

VAULT_NS="${VAULT_NS:-vault}"
CERT_MANAGER_NS="${CERT_MANAGER_NS:-cert-manager}"
NICO_MANAGE_DEFAULT_STORAGE_CLASS="${NICO_MANAGE_DEFAULT_STORAGE_CLASS:-true}"
NICO_STORAGE_CLASS="${NICO_STORAGE_CLASS:-local-path-persistent}"
# The DPF operator chart comes from the pinned helm-prereqs/doca-platform
# commit: the git submodule in a git checkout, or a clone of the commit in
# doca-platform.pin from the packaged chart (bump both together to move
# versions). NICO_DPF_SRC points at a local checkout instead (airgapped or
# self-managed).
NICO_DPF_SRC="${NICO_DPF_SRC:-}"
NICO_DPF_NGC_API_KEY="${NICO_DPF_NGC_API_KEY:-${REGISTRY_PULL_SECRET:-}}"
NICO_DPF_NICO_NGC_API_KEY="${NICO_DPF_NICO_NGC_API_KEY:-${NICO_DPF_NGC_API_KEY}}"
# DPF operator image. Defaults to the public NGC image (anonymous pull). To use
# your own registry (mirror or self-built, e.g. matching NICO_IMAGE_REGISTRY),
# set NICO_DPF_IMAGE_REPO/_TAG and NICO_DPF_IMAGE_PULL_SECRET. The tag defaults
# to dpf-versions.toml. Keep the source chart pin compatible with that version.
NICO_DPF_IMAGE_REPO="${NICO_DPF_IMAGE_REPO:-nvcr.io/nvidia/doca/dpf-system}"
NICO_DPF_IMAGE_TAG="${NICO_DPF_IMAGE_TAG:-}"
if "${INSTALL_DPF}" && [[ -z "${NICO_DPF_IMAGE_TAG}" ]]; then
    NICO_DPF_IMAGE_TAG="v$(python3 "${SCRIPT_DIR}/read-dpf-version.py")"
fi
# RMS (rack-manager chart, phase 5c). The chart ships as the helm-prereqs/nv-rms
# git submodule, pinned to a reviewed nv-rms commit (bump the pin to move
# versions). Image tags are git-describe style and decoupled from the chart -
# NICO_RMS_IMAGE_TAG has no default and preflight requires it when RMS install
# is enabled.
NICO_RMS_CHART="${NICO_RMS_CHART:-}"
NICO_RMS_IMAGE_REPO="${NICO_RMS_IMAGE_REPO:-nvcr.io/0837451325059433/rms-dev/rms-api}"
NICO_RMS_IMAGE_TAG="${NICO_RMS_IMAGE_TAG:-}"
NICO_RMS_NGC_API_KEY="${NICO_RMS_NGC_API_KEY:-${REGISTRY_PULL_SECRET:-}}"
# The namespace is fixed: NICo Core's chart defaults dial
# rms-api-server.rack-manager.svc.cluster.local, and the ESO sync,
# health-check, and clean.sh all assume it. Not overridable by design.
_RMS_NS="rack-manager"
# Optional chart-version overrides for NICo-owned DPF services. Useful when
# testing a dev/PR image whose baked-in version was never published to the
# chart registry — point at the latest published version instead.
NICO_DPF_DPU_AGENT_CHART_VERSION="${NICO_DPF_DPU_AGENT_CHART_VERSION:-}"
NICO_DPF_FMDS_CHART_VERSION="${NICO_DPF_FMDS_CHART_VERSION:-}"
NICO_DPF_DHCP_SERVER_CHART_VERSION="${NICO_DPF_DHCP_SERVER_CHART_VERSION:-}"
NICO_DPF_OTEL_CHART_VERSION="${NICO_DPF_OTEL_CHART_VERSION:-}"

# ---------------------------------------------------------------------------
# Failure handler — offer to run clean.sh if setup exits with an error.
# Registered AFTER preflight so preflight aborts don't trigger it.
# ---------------------------------------------------------------------------
_SETUP_PHASE="initializing"
# Set true only while Kamaji's DataStore webhook is relaxed to Ignore during the
# cold-start deadlock break, so the EXIT trap can restore Fail if we abort in
# between and never leave admission validation fail-open.
_KAMAJI_WH_RELAXED=false
# Set after the normal-flow cleanup below succeeds. Until then, the EXIT trap
# retries the cleanup so legacy plaintext credentials cannot survive a failure
# in an earlier installation phase.
_LEGACY_DPF_BOOTSTRAP_CLEANED=false
_BMC_V0_BOOTSTRAP_SECRET_NAME="nico-bmc-v0-credentials"
_BMC_V0_BOOTSTRAP_SECRET_KEY="credentials.yaml"
_BMC_V0_BOOTSTRAP_PURPOSE="bmc-site-wide-root-v0"
_BMC_V0_BOOTSTRAP_ENABLED=false
_CORE_VALUES_INSPECTOR_CHART="${SCRIPT_DIR}/internal/core-values-inspector"
# Secret that nico-api mounts for the opt-in KMIP KEK provider. setup.sh
# creates it from NICO_KMIP_CLIENT_DIR with exactly these keys and marks it
# with the managed-by label, so a rerun never overwrites an operator's Secret.
_KMIP_CLIENT_SECRET_NAME="nico-kmip-client"
_KMIP_CLIENT_SECRET_FILES=(ca.pem client.pem client.key)

_append_bmc_v0_core_values() {
    NICO_CORE_CMD+=(
        --set-string "nico-api.credentials.bmcSiteWideRootSource=local"
        --set-string "nico-api.credentials.file.existingSecret.name=${_BMC_V0_BOOTSTRAP_SECRET_NAME}"
        --set-string "nico-api.credentials.file.existingSecret.key=${_BMC_V0_BOOTSTRAP_SECRET_KEY}"
    )
}

_prepare_core_legacy_alias_namespaces() {
    local _namespaces _namespace _existing

    # Reuse the final release, chart and options after `helm upgrade --install`.
    # Stream manifests so --debug never prints rendered Secrets. An empty alias
    # template is valid, so do not select it with Helm's --show-only option.
    if ! _namespaces="$(
        (cd "${SCRIPT_DIR}/.." && helm template "${NICO_CORE_CMD[@]:3}") |
            python3 -c '
import re
import sys
import yaml

def namespace_name(value):
    if not isinstance(value, str) or not re.fullmatch(r"[a-z0-9](?:[-a-z0-9]{0,61}[a-z0-9])?", value):
        raise ValueError("invalid namespace")
    return value

aliases = set()
chart_namespaces = set()
try:
    for manifest in yaml.safe_load_all(sys.stdin):
        if manifest is None:
            continue
        metadata = manifest.get("metadata", {})
        if manifest.get("kind") == "Namespace":
            chart_namespaces.add(namespace_name(metadata["name"]))
        elif (manifest.get("kind") == "Service"
              and manifest.get("spec", {}).get("type") == "ExternalName"
              and "nico.nvidia.com/legacy-alias-of" in metadata.get("labels", {})):
            namespace = metadata.get("namespace")
            # An omitted namespace uses the already-prepared release namespace.
            if namespace not in (None, ""):
                aliases.add(namespace_name(namespace))
except (yaml.YAMLError, AttributeError, KeyError, TypeError, ValueError):
    print("Error: invalid legacy-alias namespace metadata in the Core chart.", file=sys.stderr)
    sys.exit(1)

for namespace in sorted(aliases - chart_namespaces):
    print(namespace)
'
    )"; then
        echo "Error: could not determine legacy-alias namespaces from the Core chart." >&2
        return 1
    fi

    while IFS= read -r _namespace; do
        [[ -n "${_namespace}" ]] || continue
        if ! _existing="$(kubectl get namespace "${_namespace}" --ignore-not-found -o name)"; then
            echo "Error: could not inspect legacy-alias namespace ${_namespace}." >&2
            return 1
        fi
        if [[ -z "${_existing}" ]]; then
            if ! kubectl create namespace "${_namespace}"; then
                echo "Error: could not create legacy-alias namespace ${_namespace}." >&2
                return 1
            fi
        fi
    done <<< "${_namespaces}"
}

_nico_api_credential_file_secret_name() {
    local _file="$1"
    local _rendered=""
    local _secret_json=""
    local _secret_name=""

    if ! _rendered="$(helm template core-values-inspector \
            "${_CORE_VALUES_INSPECTOR_CHART}" \
            -f "${_file}" \
            --show-only templates/credential-file-secret-name.yaml)"; then
        echo "Error: could not parse nico-api credential-file values in ${_file}." >&2
        return 1
    fi

    _secret_json="$(printf '%s\n' "${_rendered}" | awk '
        /^[[:space:]]*\{"credentialFileSecretName":/ {
            sub(/^[[:space:]]*/, "")
            print
            exit
        }
    ')"
    if [[ -z "${_secret_json}" ]] || \
       ! _secret_name="$(printf '%s\n' "${_secret_json}" | \
            jq -er '.credentialFileSecretName | strings')"; then
        echo "Error: nico-api credential-file values in ${_file} did not render a Secret name." >&2
        return 1
    fi

    printf '%s\n' "${_secret_name}"
}

_prepare_bmc_v0_bootstrap_secret_untraced() {
    local _configured_secret="${1:-}"
    local _secret_json=""
    local _purpose=""
    local _encoded_credentials=""
    local _existing_password_b64=""
    local _bootstrap_password_b64=""

    _BMC_V0_BOOTSTRAP_ENABLED=false

    # The setup-managed credential exists only to bootstrap DPF. A non-DPF
    # rerun must not adopt a leftover Secret or force local credential
    # ownership onto Core.
    if ! "${INSTALL_DPF}"; then
        return 0
    fi

    if [[ -n "${_configured_secret}" && \
          "${_configured_secret}" != "${_BMC_V0_BOOTSTRAP_SECRET_NAME}" ]]; then
        if [[ -n "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
            echo "Error: NICO_DPF_BMC_ROOT_PASSWORD cannot replace the configured credential-file Secret '${_configured_secret}'." >&2
            echo "  Add bmc_site_wide_root to that Secret and omit the environment variable." >&2
            return 1
        fi
        return 0
    fi

    if ! _secret_json="$(kubectl get secret "${_BMC_V0_BOOTSTRAP_SECRET_NAME}" \
            -n nico-system --ignore-not-found -o json)"; then
        echo "Error: could not inspect Secret nico-system/${_BMC_V0_BOOTSTRAP_SECRET_NAME}." >&2
        return 1
    fi

    if [[ -n "${_secret_json}" ]]; then
        _purpose="$(jq -r \
            '.metadata.annotations["nico.nvidia.com/credential-purpose"] // ""' \
            <<< "${_secret_json}")"
        if [[ "${_purpose}" != "${_BMC_V0_BOOTSTRAP_PURPOSE}" ]]; then
            if [[ -n "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
                echo "Error: Secret nico-system/${_BMC_V0_BOOTSTRAP_SECRET_NAME} exists but is not managed by setup.sh." >&2
                echo "  Rename it, configure it explicitly without NICO_DPF_BMC_ROOT_PASSWORD, or remove it after verifying it is unused." >&2
                return 1
            fi
            return 0
        fi

        if ! _encoded_credentials="$(jq -er \
                --arg key "${_BMC_V0_BOOTSTRAP_SECRET_KEY}" \
                '.data[$key] | strings' <<< "${_secret_json}")" || \
           [[ -z "${_encoded_credentials}" ]] || \
           ! _existing_password_b64="$(printf '%s' "${_encoded_credentials}" | base64 -d | \
                jq -jer 'select(.bmc_site_wide_root.username == "admin") | .bmc_site_wide_root.password | strings | select(length > 0)' | \
                base64 | tr -d '\n')" || \
           [[ -z "${_existing_password_b64}" ]]; then
            echo "Error: setup-managed Secret nico-system/${_BMC_V0_BOOTSTRAP_SECRET_NAME} is malformed." >&2
            return 1
        fi
        if [[ -n "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
            _bootstrap_password_b64="$(printf '%s' "${_BMC_V0_BOOTSTRAP_PASSWORD}" | \
                base64 | tr -d '\n')"
            if [[ "${_existing_password_b64}" != "${_bootstrap_password_b64}" ]]; then
                echo "Error: NICO_DPF_BMC_ROOT_PASSWORD differs from the existing setup-managed version-0 credential." >&2
                echo "  setup.sh will not replace a credential that managed hardware may already use." >&2
                return 1
            fi
        fi

        _BMC_V0_BOOTSTRAP_ENABLED=true
        echo "Reusing setup-managed site-wide BMC version-0 Secret"
        return 0
    fi

    if [[ -n "${_configured_secret}" && -z "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]]; then
        echo "Error: configured credential-file Secret nico-system/${_configured_secret} does not exist." >&2
        echo "  Create it or set NICO_DPF_BMC_ROOT_PASSWORD so setup.sh can seed it." >&2
        return 1
    fi

    [[ -z "${_BMC_V0_BOOTSTRAP_PASSWORD}" ]] && return 0

    if ! printf '%s' "${_BMC_V0_BOOTSTRAP_PASSWORD}" | \
        jq -Rs '{bmc_site_wide_root: {username: "admin", password: .}}' | \
        kubectl create secret generic "${_BMC_V0_BOOTSTRAP_SECRET_NAME}" \
            -n nico-system \
            --from-file="${_BMC_V0_BOOTSTRAP_SECRET_KEY}=/dev/stdin" \
            --dry-run=client -o json | \
        jq --arg purpose "${_BMC_V0_BOOTSTRAP_PURPOSE}" '
            .metadata.labels = ((.metadata.labels // {}) +
                {"app.kubernetes.io/managed-by": "helm-prereqs"}) |
            .metadata.annotations = ((.metadata.annotations // {}) +
                {"nico.nvidia.com/credential-purpose": $purpose})
        ' | kubectl create -f - >/dev/null; then
        echo "Error: could not create Secret nico-system/${_BMC_V0_BOOTSTRAP_SECRET_NAME}." >&2
        return 1
    fi

    _BMC_V0_BOOTSTRAP_ENABLED=true
    echo "Created setup-managed site-wide BMC version-0 Secret"
}

_prepare_bmc_v0_bootstrap_secret() {
    local _restore_xtrace=false
    local _prepare_rc=0

    # This function reads and decodes the credential. Keep the complete path
    # out of bash xtrace even when setup runs with --debug.
    if [[ "$-" == *x* ]]; then
        set +x
        _restore_xtrace=true
    fi
    _prepare_bmc_v0_bootstrap_secret_untraced "$@" || _prepare_rc=$?
    if "${_restore_xtrace}"; then
        set -x
    fi
    return "${_prepare_rc}"
}

_create_kmip_client_secret() {
    local _dir="$1"
    local _file=""
    local _existing=""
    local _label=""
    local _resource_version=""
    local _tab=$'\t'
    local _verb="create"
    local _err_file=""
    local _reason=""
    local _from_file_args=()

    if [[ ! -d "${_dir}" ]]; then
        echo "Error: NICO_KMIP_CLIENT_DIR='${_dir}' is not a directory." >&2
        return 1
    fi
    for _file in "${_KMIP_CLIENT_SECRET_FILES[@]}"; do
        if [[ ! -s "${_dir}/${_file}" || ! -r "${_dir}/${_file}" ]]; then
            echo "Error: NICO_KMIP_CLIENT_DIR='${_dir}' has no readable, non-empty ${_file}." >&2
            echo "  setup.sh loads ${_KMIP_CLIENT_SECRET_FILES[*]} (the CA bundle, client certificate chain, and client key) into Secret nico-system/${_KMIP_CLIENT_SECRET_NAME}." >&2
            return 1
        fi
        _from_file_args+=(--from-file="${_file}=${_dir}/${_file}")
    done

    # Reduce the existing Secret to its ownership label and resource version
    # inside the pipeline: a traced assignment of the whole object would print
    # the base64 key under --debug. Absent Secret: empty output; present:
    # "present<TAB><label><TAB><resourceVersion>".
    if ! _existing="$(kubectl get secret "${_KMIP_CLIENT_SECRET_NAME}" \
            -n nico-system --ignore-not-found -o json | \
        jq -r '"present\t" + (.metadata.labels["app.kubernetes.io/managed-by"] // "") +
            "\t" + (.metadata.resourceVersion // "")')"; then
        echo "Error: could not inspect Secret nico-system/${_KMIP_CLIENT_SECRET_NAME}." >&2
        return 1
    fi
    if [[ -n "${_existing}" ]]; then
        _label="${_existing#*${_tab}}"
        _resource_version="${_label#*${_tab}}"
        _label="${_label%%${_tab}*}"
        if [[ "${_label}" != "helm-prereqs" ]]; then
            echo "Error: Secret nico-system/${_KMIP_CLIENT_SECRET_NAME} exists but is not managed by setup.sh." >&2
            echo "  Unset NICO_KMIP_CLIENT_DIR to keep managing it yourself, or delete it so setup.sh can create it." >&2
            return 1
        fi
        if [[ -z "${_resource_version}" ]]; then
            echo "Error: could not inspect Secret nico-system/${_KMIP_CLIENT_SECRET_NAME}: it reports no resource version." >&2
            return 1
        fi
        echo "Updating Secret nico-system/${_KMIP_CLIENT_SECRET_NAME} from ${_dir}..."
    else
        echo "Creating Secret nico-system/${_KMIP_CLIENT_SECRET_NAME} from ${_dir}..."
    fi
    # kubectl reads the files itself, so key material never appears on a
    # command line or in --debug tracing. Create or replace rather than
    # apply: apply would copy the key into the last-applied-configuration
    # annotation and echoes the attempted patch when the server rejects it.
    # A replacement carries the resource version inspected above, so the
    # server answers with a conflict if the Secret changed in between; without
    # it, kubectl would fetch the current version and overwrite the Secret.
    # kubectl's diagnostics are not relayed, since a rejected object could
    # carry the key; only the server's reason code is reported.
    if [[ -n "${_existing}" ]]; then
        _verb="replace"
    fi
    _err_file="$(mktemp -t nico-kmip-secret.XXXXXX)"
    if ! kubectl create secret generic "${_KMIP_CLIENT_SECRET_NAME}" \
            -n nico-system "${_from_file_args[@]}" --dry-run=client -o json | \
        jq --arg rv "${_resource_version}" \
            '.metadata.labels = ((.metadata.labels // {}) +
                {"app.kubernetes.io/managed-by": "helm-prereqs"})
            | if $rv == "" then . else .metadata.resourceVersion = $rv end' | \
        kubectl "${_verb}" -f - 2>"${_err_file}"; then
        _reason="$(sed -n -E 's/^Error from server \(([A-Za-z]+)\).*/\1/p' "${_err_file}" | head -n 1)"
        rm -f "${_err_file}"
        echo "Error: could not ${_verb} Secret nico-system/${_KMIP_CLIENT_SECRET_NAME}${_reason:+ (kubectl reported ${_reason})}." >&2
        if [[ "${_reason}" == "Conflict" ]]; then
            echo "  The Secret changed after setup.sh inspected it; rerun setup.sh to re-check it." >&2
        elif [[ -z "${_reason}" ]]; then
            echo "  kubectl failed without a server reason; its output is withheld because a rejected object could carry the key. Run 'kubectl -n nico-system get secret ${_KMIP_CLIENT_SECRET_NAME}' to check cluster access." >&2
        fi
        return 1
    fi
    rm -f "${_err_file}"
}

_current_core_uses_setup_bmc_v0_secret() {
    local _release_names=""
    local _current_values=""
    local _jq_rc=0

    if ! _release_names="$(helm list \
            --namespace nico-system --filter '^nico$' --short)"; then
        echo "Error: could not inspect installed NICo Core releases." >&2
        return 2
    fi
    [[ "${_release_names}" == "nico" ]] || return 1

    if ! _current_values="$(helm get values nico \
            --namespace nico-system --output json)"; then
        echo "Error: could not inspect installed NICo Core values." >&2
        return 2
    fi
    jq -e \
        --arg name "${_BMC_V0_BOOTSTRAP_SECRET_NAME}" \
        --arg key "${_BMC_V0_BOOTSTRAP_SECRET_KEY}" '
            .["nico-api"].credentials.bmcSiteWideRootSource == "local" and
            .["nico-api"].credentials.file.existingSecret.name == $name and
            .["nico-api"].credentials.file.existingSecret.key == $key
        ' <<< "${_current_values}" >/dev/null || _jq_rc=$?
    case "${_jq_rc}" in
        0) return 0 ;;
        1) return 1 ;;
        *)
            echo "Error: installed NICo Core values are not valid JSON." >&2
            return 2
            ;;
    esac
}

_cleanup_legacy_dpf_bootstrap_credentials() {
    local _job_rc=0
    local _secret_rc=0

    # Stop the credential Job first: a still-running pod holds the BMC password
    # in its environment, so it must be gone before its source Secrets.
    kubectl delete job dpf-set-bmc-root -n nico-system \
        --ignore-not-found --wait=true --timeout=60s >/dev/null || _job_rc=$?
    kubectl delete secret dpf-bmc-root-pw dpf-admincli-cert -n nico-system \
        --ignore-not-found >/dev/null || _secret_rc=$?

    if (( _job_rc != 0 )); then
        return "${_job_rc}"
    fi
    return "${_secret_rc}"
}

_on_failure() {
    local _rc=$?
    local _cmd="${BASH_COMMAND}"
    # Always remove the rendered DPF values tempfile (it holds the full site
    # config), regardless of success or failure.
    rm -f "${_DPF_VALUES:-}" 2>/dev/null || true
    if [[ "${_LEGACY_DPF_BOOTSTRAP_CLEANED:-false}" != "true" ]]; then
        _cleanup_legacy_dpf_bootstrap_credentials >/dev/null 2>&1 || true
    fi
    # Restore Kamaji's DataStore webhook to Fail if a mid-run errexit left it
    # relaxed to Ignore during the deadlock break — never exit fail-open.
    if [[ "${_KAMAJI_WH_RELAXED:-false}" == "true" ]]; then
        _kamaji_patch_failurepolicy Fail 2>/dev/null || true
        _KAMAJI_WH_RELAXED=false
    fi
    [[ ${_rc} -eq 0 ]] && return              # clean exit — nothing to do
    [[ "${_SETUP_PHASE}" == "complete" ]] && return  # finished successfully

    echo ""
    echo "========================================================================="
    echo "  SETUP FAILED"
    echo "  Phase   : ${_SETUP_PHASE}"
    echo "  Command : ${_cmd}"
    echo "  Code    : ${_rc}"
    echo "========================================================================="
    echo ""
    echo "  The cluster may be in a partially installed state."
    echo "  clean.sh will remove all resources installed by this run and"
    echo "  return the cluster to a clean state."
    echo ""
    # Prompt only when this process can actually read from the controlling TTY.
    if ! { exec 3</dev/tty; } 2>/dev/null; then
        echo "  No interactive TTY — skipping cleanup prompt. To clean up manually:"
        echo "    ${SCRIPT_DIR}/clean.sh"
        return
    fi
    if ! read -r -p "  ➤  Run clean.sh to revert the cluster now? [y/N] " _clean_reply <&3; then
        exec 3<&-
        echo ""
        echo "  No interactive response — skipping cleanup prompt. To clean up manually:"
        echo "    ${SCRIPT_DIR}/clean.sh"
        return
    fi
    exec 3<&-
    echo ""
    if [[ "${_clean_reply:-N}" =~ ^[Yy]$ ]]; then
        echo "  Running clean.sh..."
        "${SCRIPT_DIR}/clean.sh" || true
        echo ""
        echo "  Cleanup complete. Fix the issue above and re-run setup.sh."
    else
        echo "  Skipped. To clean up manually:"
        echo "    ${SCRIPT_DIR}/clean.sh"
    fi
}
trap '_on_failure' EXIT

# ---------------------------------------------------------------------------
# Ensure helmfile is installed
# ---------------------------------------------------------------------------
if ! command -v helmfile &>/dev/null; then
    echo "helmfile not found — installing..."
    if command -v brew &>/dev/null; then
        brew install helmfile
    else
        # Download the latest release binary for Linux
        HELMFILE_VERSION="$(curl -fsSL https://api.github.com/repos/helmfile/helmfile/releases/latest \
            | grep '"tag_name"' | sed 's/.*"tag_name": *"v\([^"]*\)".*/\1/')"
        ARCH="$(uname -m)"
        [[ "${ARCH}" == "x86_64" ]] && ARCH="amd64"
        [[ "${ARCH}" == "aarch64" ]] && ARCH="arm64"
        curl -fsSL "https://github.com/helmfile/helmfile/releases/download/v${HELMFILE_VERSION}/helmfile_${HELMFILE_VERSION}_linux_${ARCH}.tar.gz" \
            | tar -xz -C /usr/local/bin helmfile
        chmod +x /usr/local/bin/helmfile
    fi
    echo "helmfile $(helmfile --version) installed"
fi

# ---------------------------------------------------------------------------
# DNS check — verify cluster DNS is working before proceeding.
#
# Two supported setups:
#   Kubespray clusters: NodeLocal DNSCache DaemonSet (nodelocaldns) in kube-system.
#                       The ConfigMap and ServiceAccount are created by Kubespray;
#                       this script deploys the DaemonSet if it is missing.
#   kubeadm / other:   CoreDNS Deployment in kube-system. NodeLocal DNSCache is
#                       not used — we just verify CoreDNS pods are ready.
#
# We detect which setup is present by checking for the Kubespray-created
# ConfigMap (nodelocaldns). If absent, we skip the nodelocaldns DaemonSet
# entirely and check CoreDNS instead.
# ---------------------------------------------------------------------------
_SETUP_PHASE="cluster DNS check"
echo "=== Checking cluster DNS ==="

if kubectl get configmap nodelocaldns -n kube-system &>/dev/null; then
    # Kubespray cluster — NodeLocal DNSCache is expected
    NODEDNS_READY="$(kubectl get daemonset nodelocaldns -n kube-system \
        -o jsonpath='{.status.numberReady}' 2>/dev/null || echo "0")"
    NODEDNS_DESIRED="$(kubectl get daemonset nodelocaldns -n kube-system \
        -o jsonpath='{.status.desiredNumberScheduled}' 2>/dev/null || echo "-1")"

    if [[ "${NODEDNS_READY}" == "${NODEDNS_DESIRED}" && \
          "${NODEDNS_DESIRED}" != "0" && "${NODEDNS_DESIRED}" != "-1" ]]; then
        echo "DNS OK — nodelocaldns ${NODEDNS_READY}/${NODEDNS_DESIRED} ready"
    else
        echo "NodeLocal DNSCache not ready (${NODEDNS_READY}/${NODEDNS_DESIRED}) — deploying DaemonSet..."
        # apply may fail with "selector immutable" if DaemonSet already exists
        kubectl apply -f operators/nodelocaldns-daemonset.yaml 2>/dev/null || true
        kubectl rollout status daemonset/nodelocaldns -n kube-system --timeout=120s
        echo "NodeLocal DNSCache ready — waiting 10s for iptables to converge..."
        sleep 10
    fi
else
    # kubeadm or other cluster — check CoreDNS instead
    COREDNS_READY="$(kubectl get deployment coredns -n kube-system \
        -o jsonpath='{.status.readyReplicas}' 2>/dev/null || echo "0")"
    COREDNS_DESIRED="$(kubectl get deployment coredns -n kube-system \
        -o jsonpath='{.spec.replicas}' 2>/dev/null || echo "0")"

    if [[ "${COREDNS_READY}" -ge 1 ]]; then
        echo "DNS OK — CoreDNS ${COREDNS_READY}/${COREDNS_DESIRED} ready (nodelocaldns not present, skipping)"
    else
        echo "WARNING: CoreDNS is not ready (${COREDNS_READY}/${COREDNS_DESIRED}) — DNS resolution may fail"
        echo "  Check CoreDNS pods: kubectl get pods -n kube-system -l k8s-app=kube-dns"
        echo "  Continuing — some later steps may fail if DNS is broken"
    fi
fi

# ---------------------------------------------------------------------------
# 1. local-path-provisioner (no Helm chart — raw manifest)
# ---------------------------------------------------------------------------
_SETUP_PHASE="[1/6] local-path-provisioner"
echo "=== [1/6] local-path-provisioner ==="

# clean.sh sweeps orphaned host directories with a per-node pod that carries a
# snapshot of which PVs were live when it was created. One left Pending by an
# interrupted teardown (image pull, node offline) would still be holding that
# stale snapshot, and could start after the PVs below exist and delete their
# directories. Clear any before provisioning storage.
# This check gates data loss, so it fails closed: a suppressed error here would
# let storage be provisioned while such a pod is still able to delete it.
if ! _STALE_SWEEP="$(kubectl get pods -n kube-system \
    -l nico-lpp-sweep=true -o name 2>/dev/null)"; then
    echo "ERROR: could not check for clean.sh sweep pods — refusing to provision storage" >&2
    exit 1
fi

if [[ -n "${_STALE_SWEEP}" ]]; then
    echo "  Removing sweep pods left by an interrupted clean.sh..."
    kubectl delete pod -n kube-system -l nico-lpp-sweep=true \
        --ignore-not-found --wait --timeout=60s 2>/dev/null || true

    if ! _STALE_SWEEP="$(kubectl get pods -n kube-system \
        -l nico-lpp-sweep=true -o name 2>/dev/null)" || [[ -n "${_STALE_SWEEP}" ]]; then
        echo "ERROR: sweep pods from a previous clean.sh are still present in kube-system." >&2
        echo "       They can delete newly provisioned PV directories. Remove them first:" >&2
        echo "         kubectl delete pod -n kube-system -l nico-lpp-sweep=true" >&2
        exit 1
    fi
fi

kubectl apply -f operators/local-path-provisioner.yaml
# StorageClass provisioner is immutable — delete before apply so a stale
# provisioner from a previous install doesn't block the update.
kubectl delete -f operators/storageclass-local-path-persistent.yaml \
    --ignore-not-found 2>/dev/null || true
kubectl apply -f operators/storageclass-local-path-persistent.yaml
kubectl rollout status deployment/local-path-provisioner -n local-path-storage --timeout=120s
if [[ "${NICO_MANAGE_DEFAULT_STORAGE_CLASS}" == "true" ]]; then
    # Mark local-path as the cluster default StorageClass so workloads that
    # don't specify one (e.g. NICo REST postgres, Temporal) get a valid
    # provisioner.
    kubectl annotate storageclass local-path \
        storageclass.kubernetes.io/is-default-class=true --overwrite
else
    echo "NICO_MANAGE_DEFAULT_STORAGE_CLASS=${NICO_MANAGE_DEFAULT_STORAGE_CLASS}; leaving default StorageClass unchanged"
fi

# ---------------------------------------------------------------------------
# 1b. postgres-operator — Zalando operator must be up (CRD registered) before
#     the NICo prereqs chart creates the postgresql resource in Phase 5.
#     No TLS dependency — install early.
# ---------------------------------------------------------------------------
_SETUP_PHASE="[1b] postgres-operator"
echo "=== [1b] postgres-operator ==="
helmfile sync -l name=postgres-operator

# ---------------------------------------------------------------------------
# 1c. MetalLB — LoadBalancer service provider (BGP or L2 mode).
#     No TLS/PKI dependency — installed early so it is ready before NICo Core
#     deploys LoadBalancer services (NICo Core API, dhcp, dns, pxe, ssh-console-rs).
#
#     CRDs are managed externally (not by the helm release) and applied before
#     and after helmfile sync. Site-specific config (IPAddressPool, BGPPeer,
#     BGPAdvertisement) is applied from --metallb-config <path> if provided,
#     otherwise from values/metallb-config.yaml.
# ---------------------------------------------------------------------------
_SETUP_PHASE="[1c] MetalLB"
echo "=== [1c] MetalLB ==="

# CRDs are applied directly (server-side), not helm-managed: MetalLB's cert
# rotator takes SSA ownership of the CRD conversion-webhook caBundle after
# install, so a helm-managed CRD upgrade conflicts on every re-sync (see
# operators/values/metallb.yaml crds.enabled=false). --force-conflicts keeps
# this idempotent against the rotator's field ownership.
#
# Upgrade path (2.0→2.1): prior to 2.1, crds.enabled defaulted to true, so CRDs
# were helm-managed template resources tracked in the release manifest. The 2.1
# upgrade sets crds.enabled=false; if helm still owns the CRDs it would delete
# them — and Kubernetes garbage-collects all IPAddressPool/BGPPeer/BGPAdvertisement
# instances along with the CRD schema, causing data loss and breaking site config.
#
# Strategy:
#   1. Strip helm ownership labels from any existing metallb CRDs so helm cannot
#      delete them during the upgrade (prevents both schema and instance deletion).
#   2. Apply CRDs directly before and after helmfile sync for idempotency.
#   3. On sync failure, attempt CRD restoration before returning the error.
#   4. Wait for CRDs to reach Established=True before applying site objects.
#
# Single source of truth for the chart version is the metallb release in
# helmfile.yaml — read it from there so this bootstrap and the helm release
# cannot drift when the version is bumped.
METALLB_CHART_VERSION="$(awk '/chart: metallb\/metallb/{found=1} found && /^[[:space:]]*version:/{gsub(/"/,"",$2); print $2; exit}' helmfile.yaml)"
if [[ -z "${METALLB_CHART_VERSION}" ]]; then
    echo "ERROR: could not read the metallb chart version from helmfile.yaml" >&2
    exit 1
fi

# Helper: render and server-side apply only the CRD documents from the chart.
# The awk filter emits only CustomResourceDefinition documents, splitting on
# '---' separator lines itself (POSIX awk/mawk/BusyBox treat a multi-character
# RS as its first character only, so RS="\n---\n" is not portable). helm's
# stderr is left attached so a repo/render failure says what actually broke
# instead of surfacing as a confusing kubectl parse error downstream.
_apply_metallb_crds() {
    helm template metallb metallb/metallb --version "${METALLB_CHART_VERSION}" -n metallb-system --include-crds \
        | awk '
            /^---[[:space:]]*$/ { if (doc ~ /kind: CustomResourceDefinition/) printf "%s---\n", doc; doc = ""; next }
            { doc = doc $0 "\n" }
            END { if (doc ~ /kind: CustomResourceDefinition/) printf "%s", doc }' \
        | kubectl apply --server-side --force-conflicts -f -
}

# Strip helm ownership labels/annotations from any existing metallb CRDs so that
# helmfile sync cannot delete them when transitioning from crds.enabled=true (2.0)
# to crds.enabled=false (2.1). Without this, helm deletes the CRD schema AND all
# stored IPAddressPool/BGPPeer/BGPAdvertisement instances — causing data loss that
# cannot be recovered by re-applying the schema alone.
echo "Removing helm ownership from any existing MetalLB CRDs (prevents instance deletion on upgrade)..."
while IFS= read -r crd; do
    [[ -z "${crd}" ]] && continue
    if kubectl get "${crd}" -o jsonpath='{.metadata.labels.app\.kubernetes\.io/managed-by}' 2>/dev/null \
            | grep -q 'Helm'; then
        kubectl annotate "${crd}" \
            meta.helm.sh/release-name- \
            meta.helm.sh/release-namespace- \
            --overwrite 2>/dev/null || true
        kubectl label "${crd}" \
            app.kubernetes.io/managed-by- \
            --overwrite 2>/dev/null || true
        echo "  Stripped helm ownership from ${crd}"
    fi
done < <(kubectl get crd -o name 2>/dev/null | grep '\.metallb\.io$' || true)

echo "Applying MetalLB CRDs (server-side)..."
_apply_metallb_crds

# Capture helmfile sync exit code so CRDs can be restored even on failure.
# With set -e active, the || construct is required to prevent immediate exit.
_metallb_sync_rc=0
helmfile sync -l name=metallb || _metallb_sync_rc=$?

# Re-apply CRDs after the helm sync regardless of success or failure.
# On success: idempotent safety net for any ownership-change edge cases.
# On failure: best-effort restoration so a failed upgrade does not leave the
#             cluster without CRDs (which breaks all LoadBalancer services).
echo "Re-applying MetalLB CRDs (post-sync)..."
_apply_metallb_crds || true

if [[ "${_metallb_sync_rc}" -ne 0 ]]; then
    echo "ERROR: helmfile sync for metallb failed (exit ${_metallb_sync_rc}); CRDs have been restored." >&2
    exit "${_metallb_sync_rc}"
fi

# Wait for CRDs to reach Established=True before applying site objects.
# kubectl apply on the CRDs returns before the API server has registered
# the new types; applying IPAddressPool immediately can fail with
# "no matches for kind".
echo "Waiting for MetalLB CRDs to be established..."
kubectl wait --for=condition=Established \
    crd/ipaddresspools.metallb.io \
    crd/bgppeers.metallb.io \
    crd/bgpadvertisements.metallb.io \
    --timeout=60s

echo "Waiting for MetalLB controller to be ready..."
kubectl wait --for=condition=Available deployment/metallb-controller \
    -n metallb-system --timeout=120s

echo "Applying MetalLB site config (IPAddressPool, BGPPeer, BGPAdvertisement)..."
if [[ -n "${METALLB_CONFIG}" ]]; then
    if [[ -d "${METALLB_CONFIG}" ]]; then
        kubectl apply -k "${METALLB_CONFIG}"
    else
        kubectl apply -f "${METALLB_CONFIG}"
    fi
else
    kubectl apply -f "${SCRIPT_DIR}/values/metallb-config.yaml"
fi
echo "MetalLB ready"

# ---------------------------------------------------------------------------
# 1d. Contour/Envoy — optional Ingress controller.
#     Install after MetalLB so the Envoy LoadBalancer Service can receive an
#     external address. Skip this when the cluster already has an Ingress
#     controller.
# ---------------------------------------------------------------------------
if [[ "${INSTALL_CONTOUR}" == "true" ]]; then
    _SETUP_PHASE="[1d] Contour/Envoy"
    echo "=== [1d] Contour/Envoy ==="
    # helmfile sync runs `helm upgrade --install`, so a contour release already
    # in projectcontour is upgraded rather than rejected. Left unchecked that
    # reconfigures a site's own ingress controller with our values and stamps it
    # with the ownership label clean.sh keys on, which would then delete it.
    # Only a release using our own name reaches this: a foreign release under a
    # different name makes the sync a fresh install, and Helm refuses that
    # because the cluster-scoped IngressClass already belongs to another release.
    if kubectl get deployment contour-contour -n projectcontour &>/dev/null; then
        _CONTOUR_OWNER="$(kubectl get deployment contour-contour -n projectcontour \
            -o jsonpath='{.metadata.labels.app\.kubernetes\.io/part-of}' 2>/dev/null || true)"
        if [[ "${_CONTOUR_OWNER}" != "nico" ]]; then
            echo "ERROR: projectcontour already runs a Contour that NICo does not manage." >&2
            echo "  Drop --install-contour and point nico-rest-api.ingress.className at it," >&2
            echo "  or remove it first: helm uninstall contour -n projectcontour" >&2
            exit 1
        fi
    fi
    # No --include-needs. Phase 1c above already installed MetalLB, and pulling
    # it in here would re-sync that release without the CRD apply/re-apply that
    # phase 1c wraps around it. The release sets wait: true, so this returns
    # only once Contour and the Envoy DaemonSet are ready.
    helmfile sync -l name=contour
    echo "Contour/Envoy ready"
else
    echo "Skipping Contour/Envoy (set NICO_INSTALL_CONTOUR=true or pass --install-contour to install it)"
fi

# ---------------------------------------------------------------------------
# 2. cert-manager + Prometheus CRDs + site CA / Vault TLS bootstrap
#    cert-manager must be up before we can issue certs. The site-root CA and
#    the site-issuer ClusterIssuer (templates/site-issuer.yaml) are created on
#    every install. With Vault they sign Vault's own TLS secrets
#    (nicoca-vault-client, vault-raft-tls), which must exist BEFORE vault
#    starts. Without Vault (--skip-vault) site-issuer signs every NICo
#    service certificate in place of vault-nico-issuer.
# ---------------------------------------------------------------------------
if "${INSTALL_VAULT}"; then
    _SETUP_PHASE="[2/6] cert-manager + Vault TLS bootstrap"
else
    _SETUP_PHASE="[2/6] cert-manager + site CA bootstrap"
fi
echo "=== ${_SETUP_PHASE} ==="
helmfile sync -l name=cert-manager

kubectl apply --server-side -f operators/crds/ \
    --field-manager=helmfile --force-conflicts

_SITE_CA_RENDER_ARGS=(
    --show-only templates/site-root-certificate.yaml
)
# Render in the same mode phase 5 installs, so the chart's toggles are read as
# that sync reads them.
_SITE_CA_MODE_ARGS=()
if "${INSTALL_VAULT}"; then
    kubectl create namespace "${VAULT_NS}" 2>/dev/null || true
else
    _SITE_CA_MODE_ARGS+=(--set vault.enabled=false)
fi
# templates/site-issuer.yaml renders nothing while certManager.siteIssuer.create
# is false, or vault.tls.create is false on a Vault site (a site that provides
# ClusterIssuer/site-issuer itself), and `helm template --show-only` fails on a
# template that rendered nothing, so it is selected only when it renders.
_SITE_ISSUER_RENDERED=true
if _site_issuer_probe="$(helm template nico-prereqs . --namespace nico-system \
        ${_SITE_CA_MODE_ARGS[@]+"${_SITE_CA_MODE_ARGS[@]}"} \
        --show-only templates/site-issuer.yaml 2>&1)"; then
    _SITE_CA_RENDER_ARGS+=(--show-only templates/site-issuer.yaml)
elif grep -q 'could not find template' <<<"${_site_issuer_probe}"; then
    _SITE_ISSUER_RENDERED=false
    echo "templates/site-issuer.yaml renders nothing with the chart's toggles (certManager.siteIssuer.create false, or vault.tls.create false on a Vault site): not rendering site-issuer; ClusterIssuer/site-issuer must already exist"
else
    printf '%s\n' "${_site_issuer_probe}" >&2
    exit 1
fi
if "${INSTALL_VAULT}"; then
    _SITE_CA_RENDER_ARGS+=(--show-only templates/vault-tls-certs.yaml)
fi
helm template nico-prereqs . \
    --namespace nico-system \
    --set imagePullSecrets.ngcNicoPull="${REGISTRY_PULL_SECRET:-}" \
    "${_SITE_CA_RENDER_ARGS[@]}" ${_SITE_CA_MODE_ARGS[@]+"${_SITE_CA_MODE_ARGS[@]}"} \
    | kubectl apply --server-side --field-manager=helm -f -

kubectl wait --for=condition=Ready certificate/site-root \
    -n "${CERT_MANAGER_NS}" --timeout=120s
if "${INSTALL_VAULT}"; then
    kubectl wait --for=condition=Ready certificate/nicoca-vault-client \
        -n "${VAULT_NS}" --timeout=120s
    kubectl wait --for=condition=Ready certificate/vault-raft-tls \
        -n "${VAULT_NS}" --timeout=120s
    echo "Vault TLS bootstrap complete"
elif "${_SITE_ISSUER_RENDERED}"; then
    echo "Site CA bootstrap complete (site-root CA, site-issuer ClusterIssuer)"
else
    echo "Site CA bootstrap complete (site-root CA; site-issuer is provided by the site)"
fi

# ---------------------------------------------------------------------------
# 3. vault — TLS secrets exist, pods can start. Skipped with --skip-vault; an
#    existing vault release is left as it is (never destroyed).
# ---------------------------------------------------------------------------
_SETUP_PHASE="[3/6] vault install"
if ! "${INSTALL_VAULT}"; then
    echo "=== [3/6] vault === Skipped (Vault disabled via --skip-vault / NICO_SKIP_VAULT / NICO_INSTALL_VAULT=false)"
else
    echo "=== [3/6] vault ==="
    helmfile sync -l name=vault \
        --set server.dataStorage.storageClass="${NICO_STORAGE_CLASS}" \
        --set server.auditStorage.storageClass="${NICO_STORAGE_CLASS}"

    # updateStrategy is OnDelete: a changed pod template (for example the probe
    # settings in operators/values/vault.yaml) reaches a running pod only when that
    # pod is deleted, so name the pods that still run the previous revision. The
    # controller can lag helmfile sync, so wait (up to 60s) for it to observe the
    # current generation first. Best effort: a missing StatefulSet is skipped, and
    # an unobserved generation or a failed query reports the revision as unknown
    # instead of comparing pods against stale status.
    vault_rev_unknown=""
    vault_gen=""
    vault_observed_gen=""
    for _vault_i in $(seq 1 12); do
        if vault_gen_out="$(kubectl -n "${VAULT_NS}" get statefulset vault --ignore-not-found \
            -o jsonpath='{.metadata.generation} {.status.observedGeneration}' 2>/dev/null)"; then
            read -r vault_gen vault_observed_gen <<<"${vault_gen_out}"
            vault_rev_unknown=""
            if [[ -z "${vault_gen}" || "${vault_gen}" == "${vault_observed_gen}" ]]; then
                break
            fi
            echo "  vault StatefulSet generation ${vault_gen} not yet observed (${_vault_i}/12), retrying in 5s..."
        else
            vault_gen=""
            vault_observed_gen=""
            vault_rev_unknown="kubectl query failed"
            echo "  vault StatefulSet query failed (${_vault_i}/12), retrying in 5s..."
        fi
        sleep 5
    done
    vault_update_rev=""
    vault_stale_pods=""
    if [[ -n "${vault_gen}" && "${vault_gen}" != "${vault_observed_gen}" ]]; then
        vault_rev_unknown="generation ${vault_gen} not observed within 60s"
    elif [[ -z "${vault_rev_unknown}" ]]; then
        vault_update_rev="$(kubectl -n "${VAULT_NS}" get statefulset vault --ignore-not-found \
            -o jsonpath='{.status.updateRevision}' 2>/dev/null)" || vault_rev_unknown="kubectl query failed"
        vault_stale_pods="$(kubectl -n "${VAULT_NS}" get pods -l app.kubernetes.io/name=vault,component=server \
            -o jsonpath="{range .items[?(@.metadata.labels.controller-revision-hash!='${vault_update_rev}')]}{.metadata.name} {end}" \
            2>/dev/null)" || vault_rev_unknown="kubectl query failed"
    fi
    if [[ -n "${vault_rev_unknown}" ]]; then
        echo "WARNING: could not verify the Vault StatefulSet revision (${vault_rev_unknown})."
        echo "         If operators/values/vault.yaml changed the pod template, roll the pods"
        echo "         as described in docs/manuals/upgrade.md."
    elif [[ -n "${vault_update_rev}" && -n "${vault_stale_pods// /}" ]]; then
        echo "WARNING: Vault pods still running the previous StatefulSet revision: ${vault_stale_pods% }"
        echo "         After this run, delete them one at a time, standbys first, wait for Running,"
        echo "         and run helm-prereqs/unseal_vault.sh after each one. See docs/manuals/upgrade.md."
    fi
fi

# ---------------------------------------------------------------------------
# 4. Initialize + unseal vault
#    Also sets up nico-system namespace (Helm labels + ssh-host-key)
#    so the NICo prereqs helm install can adopt it. Without Vault the
#    namespace is prepared here instead: unseal_vault.sh is what normally
#    labels it, and bootstrap_ssh_host_key.sh writes into it without
#    creating it.
# ---------------------------------------------------------------------------
if "${INSTALL_VAULT}"; then
    _SETUP_PHASE="[4/6] vault init + unseal"
    echo "=== [4/6] unseal vault ==="
    ./unseal_vault.sh
else
    _SETUP_PHASE="[4/6] nico-system namespace + SSH host key"
    echo "=== [4/6] nico-system namespace + SSH host key ==="
    # Same ownership markers as unseal_vault.sh, so the nico-prereqs release
    # (phase 5) adopts the namespace instead of failing on an unowned one.
    kubectl create namespace nico-system 2>/dev/null || true
    kubectl label namespace nico-system \
        app.kubernetes.io/managed-by=Helm --overwrite
    kubectl annotate namespace nico-system \
        meta.helm.sh/release-name=nico-prereqs \
        meta.helm.sh/release-namespace=nico-system \
        --overwrite
fi
./bootstrap_ssh_host_key.sh

# ---------------------------------------------------------------------------
# 5. external-secrets + NICo prereqs
#    nico-prereqs renders its Vault resources from NICO_PREREQS_VAULT_ENABLED
#    (values/nico-prereqs-dynamic.yaml.gotmpl). Without Vault they go away,
#    except while something still consumes them: a Deployment that mounts
#    vault-cluster-info and the token Secrets, or a Certificate that
#    vault-nico-issuer renews through the cert-manager Vault-auth
#    ServiceAccount and token. Dropping them first would keep those pods from
#    restarting and those certificates from renewing, so they are retained
#    until no consumer references Vault (_release_retained_vault_resources,
#    at the end of the run).
# ---------------------------------------------------------------------------
# Drops the Vault resources that phase 5 retained once nothing references
# Vault any more, re-probing the cluster at the end of the run (preflight.sh
# _vault_consumers); otherwise lists what still does and keeps them. A failed
# re-probe or a failed sync keeps them too and never fails the run, which is
# complete by then. Reads _VAULT_RESOURCES_RETAINED.
_release_retained_vault_resources() {
    local _remaining
    "${_VAULT_RESOURCES_RETAINED}" || return 0
    if ! _remaining="$(_vault_consumers)"; then
        echo "WARNING: could not re-inspect the Vault consumers; the Vault resources stay in nico-prereqs."
        echo "         Rerun setup.sh --skip-vault once cluster access is back to remove them."
        return 0
    fi
    if [[ -z "${_remaining}" ]]; then
        echo "No consumer references Vault any more: removing the Vault resources from nico-prereqs..."
        export NICO_PREREQS_VAULT_ENABLED=false
        # The run is complete at this point, so a failed sync keeps the (unused)
        # resources and says so instead of ending the run as a setup failure.
        if (cd "${SCRIPT_DIR}" && helmfile sync -l name=nico-prereqs); then
            echo "Vault resources removed from nico-prereqs"
        else
            echo "WARNING: the nico-prereqs sync that removes the Vault resources failed, so they stay in the release;" >&2
            echo "         everything else in this run is complete. Rerun setup.sh --skip-vault to remove them." >&2
        fi
    else
        echo "These still reference Vault, so the Vault resources stay in nico-prereqs:"
        printf '%s\n' "${_remaining}" | sed 's/^/  /'
        echo "A later setup.sh --skip-vault run that redeploys them (or reissues those Certificates from"
        echo "site-issuer) removes the Vault resources."
    fi
}

# Reads the live AppRole credentials in nico-vault-approle-tokens and the token
# in nico-vault-token and exports them for the retained nico-prereqs sync
# (values/nico-prereqs-dynamic.yaml.gotmpl renders them in place of the chart's
# empty placeholders and of the vaultroottoken read, so the sync does not need
# the vault namespace). Only a missing Secret means there is nothing to carry
# across; any other failure returns 1 so the caller stops before a sync that
# would blank credentials this run could not read. Runs with xtrace off:
# --debug (bash -x) would otherwise print the decoded secret_id and the token.
_carry_retained_approle_credentials() {
    local _restore_xtrace=false _rc=0
    if [[ "$-" == *x* ]]; then
        set +x
        _restore_xtrace=true
    fi
    _carry_retained_approle_credentials_untraced || _rc=$?
    if "${_restore_xtrace}"; then
        set -x
    fi
    return "${_rc}"
}
_carry_retained_approle_credentials_untraced() {
    local _approle_err _approle_out _role_id_b64="" _secret_id_b64=""
    _approle_err="$(mktemp)"
    # The two values are separated by a character base64 never contains, so an
    # empty role_id cannot shift the secret_id into its place.
    if _approle_out="$(kubectl get secret nico-vault-approle-tokens -n nico-system \
            -o jsonpath='{.data.VAULT_ROLE_ID}{"|"}{.data.VAULT_SECRET_ID}' 2>"${_approle_err}")"; then
        IFS='|' read -r _role_id_b64 _secret_id_b64 <<<"${_approle_out}"
    elif ! grep -q 'NotFound' "${_approle_err}"; then
        cat "${_approle_err}" >&2
        rm -f "${_approle_err}"
        echo "Error: could not read nico-vault-approle-tokens to carry the AppRole credentials across the nico-prereqs sync; fix cluster access and rerun" >&2
        return 1
    fi
    rm -f "${_approle_err}"
    # Each key is carried on its own, so a Secret that holds only one of them
    # keeps that one. A value that does not decode, or decodes to nothing, must
    # not reach the render as an empty credential: that would reset the live key.
    local _key _b64 _decoded _carried=() _missing=()
    for _key in VAULT_ROLE_ID VAULT_SECRET_ID; do
        _b64="${_role_id_b64}"
        [[ "${_key}" == VAULT_SECRET_ID ]] && _b64="${_secret_id_b64}"
        if [[ -z "${_b64}" ]]; then
            _missing+=("${_key}")
            continue
        fi
        if ! _decoded="$(base64 -d <<<"${_b64}" 2>/dev/null)" || [[ -z "${_decoded}" ]]; then
            unset NICO_PREREQS_APPROLE_ROLE_ID NICO_PREREQS_APPROLE_SECRET_ID NICO_PREREQS_VAULT_TOKEN_B64
            echo "Error: nico-vault-approle-tokens holds a ${_key} value that does not decode as base64; fix the Secret and rerun" >&2
            return 1
        fi
        if [[ "${_key}" == VAULT_ROLE_ID ]]; then
            export NICO_PREREQS_APPROLE_ROLE_ID="${_decoded}"
        else
            export NICO_PREREQS_APPROLE_SECRET_ID="${_decoded}"
        fi
        _carried+=("${_key}")
    done
    if [[ ${#_carried[@]} -eq 2 ]]; then
        echo "Carrying the live AppRole credentials in nico-vault-approle-tokens across the sync"
    elif [[ ${#_carried[@]} -eq 1 ]]; then
        echo "WARNING: nico-vault-approle-tokens holds no ${_missing[0]}, so the sync renders the chart's empty placeholder for it and carries ${_carried[0]} across; health-check.sh reports ${_missing[0]} as missing until a run with Vault installed re-creates it"
    else
        echo "WARNING: nico-vault-approle-tokens holds no AppRole credentials, so the sync renders the chart's empty placeholders; health-check.sh reports its keys as missing until a run with Vault installed re-creates them"
    fi
    # nico-vault-token is re-rendered by the sync too, from vaultroottoken in the
    # vault namespace, which a site on its way off Vault may already have
    # removed. The token the consumers already hold is carried instead (as the
    # base64 the Secret stores); the render reads vaultroottoken only without it.
    local _token_err _token_b64=""
    _token_err="$(mktemp)"
    if _token_b64="$(kubectl get secret nico-vault-token -n nico-system -o jsonpath='{.data.token}' 2>"${_token_err}")"; then
        if [[ -n "${_token_b64}" ]]; then
            export NICO_PREREQS_VAULT_TOKEN_B64="${_token_b64}"
            echo "Carrying the existing nico-vault-token across the sync"
        else
            echo "WARNING: nico-vault-token holds no token, so the sync reads vaultroottoken in the vault namespace instead"
        fi
    elif grep -q 'NotFound' "${_token_err}"; then
        echo "nico-vault-token is absent, so the sync reads vaultroottoken in the vault namespace"
    else
        cat "${_token_err}" >&2
        rm -f "${_token_err}"
        echo "Error: could not read nico-vault-token to carry it across the nico-prereqs sync; fix cluster access and rerun" >&2
        return 1
    fi
    rm -f "${_token_err}"
}

_SETUP_PHASE="[5/6] external-secrets + NICo prereqs"
echo "=== [5/6] external-secrets + NICo prereqs ==="
NICO_PREREQS_VAULT_ENABLED="${INSTALL_VAULT}"
_VAULT_RESOURCES_RETAINED=false
_NICO_PREREQS_SYNC_ARGS=()
if ! "${INSTALL_VAULT}"; then
    # A failed probe must never pass as "no consumers": that would drop
    # resources a running consumer needs.
    if ! _VAULT_CONSUMERS="$(_vault_consumers)"; then
        echo "Error: could not inspect the Vault consumers (Deployments in nico-system and cert-manager Certificates) to decide whether the Vault resources can go; fix cluster access and rerun" >&2
        exit 1
    fi
    if [[ -n "${_VAULT_CONSUMERS}" ]]; then
        NICO_PREREQS_VAULT_ENABLED=true
        _VAULT_RESOURCES_RETAINED=true
        # The retained resources only have to exist for those consumers. The
        # vault-pki-config Job is a post-upgrade hook that waits for an unsealed
        # Vault, up to the release timeout, to configure a PKI nothing new will
        # use, so it is left out of this sync; the completed Job from the Vault
        # install stays, because Helm does not track hooks in the release.
        _NICO_PREREQS_SYNC_ARGS+=(--set vault.configJob.enabled=false)
        # That Job's patch step is also what writes the real AppRole credentials
        # into nico-vault-approle-tokens after every sync re-applies the chart's
        # empty placeholders, so the live values, and the existing token in
        # nico-vault-token, are read now and handed to the render.
        _carry_retained_approle_credentials || exit 1
        echo "These still reference Vault:"
        printf '%s\n' "${_VAULT_CONSUMERS}" | sed 's/^/  /'
        echo "Keeping the Vault resources in nico-prereqs (the Vault ConfigMap and token Secrets, and the"
        echo "cert-manager Vault-auth ServiceAccount and token that vault-nico-issuer renews through) until"
        echo "no consumer references Vault."
    fi
fi
export NICO_PREREQS_VAULT_ENABLED

# re-sync ESO/v1beta1 nico-prereqs to v1.
_NICO_PREREQS_RECORDS_RC=0
_nico_prereqs_records_eso_v1beta1 || _NICO_PREREQS_RECORDS_RC=$?
if (( _NICO_PREREQS_RECORDS_RC == 2 )); then
    exit 1
fi
if (( _NICO_PREREQS_RECORDS_RC == 0 )); then
    echo "nico-prereqs still records external-secrets.io/v1beta1 objects: moving them to v1 before upgrading ESO..."
    helmfile sync -l name=nico-prereqs ${_NICO_PREREQS_SYNC_ARGS[@]+"${_NICO_PREREQS_SYNC_ARGS[@]}"}
fi
unset _NICO_PREREQS_RECORDS_RC

helmfile sync -l name=external-secrets
helmfile sync -l name=nico-prereqs ${_NICO_PREREQS_SYNC_ARGS[@]+"${_NICO_PREREQS_SYNC_ARGS[@]}"}
unset NICO_PREREQS_APPROLE_ROLE_ID NICO_PREREQS_APPROLE_SECRET_ID NICO_PREREQS_VAULT_TOKEN_B64

# ---------------------------------------------------------------------------
# Wait for postgres-operator to provision the cluster and ESO to sync creds
# before NICo Core starts (the NICo Core API needs the DB credentials Secret).
# ---------------------------------------------------------------------------
echo "Waiting for nico-pg-cluster to reach Running state..."
until kubectl get postgresql nico-pg-cluster -n postgres \
    -o jsonpath='{.status.PostgresClusterStatus}' 2>/dev/null | grep -q "Running"; do
    STATUS="$(kubectl get postgresql nico-pg-cluster -n postgres \
        -o jsonpath='{.status.PostgresClusterStatus}' 2>/dev/null || echo 'unknown')"
    echo "  nico-pg-cluster status: ${STATUS} — retrying in 10s..."
    sleep 10
done
echo "nico-pg-cluster is Running"

# Install pg_trgm on nico_rest (needed by the nico-rest-db GIN index migration).
# Zalando's preparedDatabases conflicts with the databases section, so we install
# the extension directly after the cluster is ready. Idempotent: IF NOT EXISTS.
# Wait up to 120s for the Zalando operator to create the nico_rest database.
_pg_trgm_installed=false
for _pg_i in $(seq 1 24); do
    _PG_PRIMARY="$(kubectl get pods -n postgres -l application=spilo \
        -o jsonpath='{range .items[*]}{.metadata.name} {.metadata.labels.spilo-role}{"\n"}{end}' \
        2>/dev/null | awk '$2=="master"{print $1}' | head -1)"
    if [[ -z "${_PG_PRIMARY}" ]]; then
        echo "  pg_trgm: no Patroni primary yet (${_pg_i}/24) — retrying in 5s..."
        sleep 5
        continue
    fi
    if kubectl exec -n postgres "${_PG_PRIMARY}" -- \
        su postgres -c "psql -d nico_rest -c 'CREATE EXTENSION IF NOT EXISTS pg_trgm;'" \
        2>/dev/null; then
        echo "pg_trgm ready"
        _pg_trgm_installed=true
        break
    fi
    echo "  pg_trgm: nico_rest not yet created by operator (${_pg_i}/24) — retrying in 5s..."
    sleep 5
done
if [[ "${_pg_trgm_installed}" == "false" ]]; then
    echo "  pg_trgm: nico_rest unavailable after 120s."
    echo "    → If rest.enabled=false in nico-prereqs, the nico_rest database is not created — this is expected."
    echo "    → If rest.enabled=true, the nico-rest-db migration will fail on the GIN index step."
fi

echo "Waiting for DB credentials to be synced by ESO..."
until kubectl get secret nico-system.nico.nico-pg-cluster.credentials \
    -n nico-system &>/dev/null; do
    echo "  credentials not yet synced — retrying in 5s..."
    sleep 5
done
echo "DB credentials ready"

# nico-prereqs renders the AppRole Secret only while vault.enabled, so this
# wait would never end without Vault.
if "${INSTALL_VAULT}"; then
    echo "Waiting for Vault AppRole credentials to be synced by ESO..."
    until ROLE_ID_B64="$(kubectl get secret nico-vault-approle-tokens \
            -n nico-system -o jsonpath='{.data.VAULT_ROLE_ID}' 2>/dev/null)" && \
          SECRET_ID_B64="$(kubectl get secret nico-vault-approle-tokens \
            -n nico-system -o jsonpath='{.data.VAULT_SECRET_ID}' 2>/dev/null)" && \
          [[ -n "${ROLE_ID_B64}" && -n "${SECRET_ID_B64}" ]]; do
        echo "  AppRole credentials not yet synced — retrying in 5s..."
        sleep 5
    done
    echo "Vault AppRole credentials ready"
fi

# The commit helm-prereqs/<name> is pinned to: the gitlink in a git checkout of
# this repo, else the helm-prereqs/<name>.pin file that ships with the packaged
# chart (tests keep the two equal). Prints nothing when neither exists.
#   $1 submodule name under helm-prereqs/
_pinned_submodule_commit() {
    local _name="$1" _pin
    _pin="$(git -C "${SCRIPT_DIR}/.." ls-files -s -- "helm-prereqs/${_name}" 2>/dev/null | awk '$1 == "160000" { print $2 }')"
    [[ -n "${_pin}" ]] || \
        _pin="$(grep -E -m1 '^[0-9a-f]{40}$' "${SCRIPT_DIR}/${_name}.pin" 2>/dev/null || true)"
    printf '%s' "${_pin}"
}

# Align a pinned helm-prereqs/<name> submodule to the commit this repo records.
# The pin is the supply-chain boundary: the commit is pinned and reviewed here
# and git verifies the hash on checkout, so setup.sh never clones a mutable
# ref. In a checkout of this repository (the gitlink is recorded) the submodule
# is initialized; otherwise (packaged chart, or unpacked inside an unrelated
# repository) the commit in <name>.pin is cloned shallowly instead.
# A dirty checkout is refused so the pin stays meaningful.
#   $1 submodule name under helm-prereqs/   $2 upstream URL (airgap hint)
#   $3 override to set on an airgapped host, e.g. NICO_RMS_CHART=<clone>/helm
_sync_pinned_submodule() {
    local _name="$1" _url="$2" _override="$3" _pin
    local _dir="${SCRIPT_DIR}/${_name}"
    if [[ -e "${_dir}/.git" ]] && \
       [[ -n "$(git -C "${_dir}" status --porcelain 2>/dev/null)" ]]; then
        echo "Error: helm-prereqs/${_name} has local modifications."
        echo "  → Commit/stash them upstream, restore the submodule, or point"
        echo "    ${_override%%=*} at your modified checkout explicitly."
        return 1
    fi
    if git -C "${SCRIPT_DIR}/.." ls-files -s -- "helm-prereqs/${_name}" 2>/dev/null | grep -q '^160000 '; then
        echo "Syncing the ${_name} submodule to the pinned commit..."
        if ! git -C "${SCRIPT_DIR}/.." submodule update --init --checkout --depth 1 -- "helm-prereqs/${_name}"; then
            echo "Error: could not sync the ${_name} submodule to the pinned commit."
            echo "  → On an airgapped host, clone ${_url} at the pinned commit"
            echo "    (git -C ${SCRIPT_DIR}/.. submodule status) and set ${_override}."
            return 1
        fi
        echo "helm-prereqs/${_name}: $(git -C "${_dir}" rev-parse --short HEAD 2>/dev/null || echo pinned)"
        return 0
    fi
    _pin="$(_pinned_submodule_commit "${_name}")"
    if [[ -z "${_pin}" ]]; then
        echo "Error: ${SCRIPT_DIR}/.. is not a git checkout of this repository and ${SCRIPT_DIR}/${_name}.pin is missing, so the ${_name} source cannot be synced."
        echo "  → Run setup.sh from a git clone of this repository or the packaged"
        echo "    nico-prereqs chart, or clone ${_url} at the pinned commit and set ${_override}."
        return 1
    fi
    if [[ -e "${_dir}/.git" && "$(git -C "${_dir}" rev-parse HEAD 2>/dev/null)" == "${_pin}" ]]; then
        echo "helm-prereqs/${_name}: ${_pin:0:9} (already at the pinned commit)"
        return 0
    fi
    echo "Cloning ${_name} at the pinned commit ${_pin:0:9} (${_name}.pin)..."
    if [[ ! -e "${_dir}/.git" ]]; then
        git init -q "${_dir}" && git -C "${_dir}" remote add origin "${_url}"
    fi
    # Fetch the commit by sha (GitHub allows it); a server that refuses a
    # shallow fetch by sha gets a full fetch and a checkout of the sha.
    if git -C "${_dir}" fetch -q --depth 1 origin "${_pin}" 2>/dev/null; then
        git -C "${_dir}" checkout -q --detach FETCH_HEAD
    else
        echo "  shallow fetch by commit refused; fetching the full history..."
        git -C "${_dir}" fetch -q origin && git -C "${_dir}" checkout -q --detach "${_pin}"
    fi || {
        echo "Error: could not clone ${_url} at the pinned commit ${_pin:0:9}."
        echo "  → On an airgapped host, clone it at that commit and set ${_override}."
        return 1
    }
    if [[ "$(git -C "${_dir}" rev-parse HEAD 2>/dev/null)" != "${_pin}" ]]; then
        echo "Error: helm-prereqs/${_name} HEAD is not the pinned commit ${_pin:0:9} after the clone."
        return 1
    fi
    echo "helm-prereqs/${_name}: ${_pin:0:9}"
}

# Warn (never fail) when the doca-platform source in use is not at the pinned
# helm-prereqs/doca-platform commit. Local git reads only, no network: a shallow
# sync carries no tags, so the release tag is not compared.
#   $1 doca-platform source dir
_warn_dpf_source_mismatch() {
    local _src="$1" _head _pin _top
    _top="$(git -C "${_src}" rev-parse --show-toplevel 2>/dev/null || true)"
    if [[ ! -e "${_src}/.git" && "${_top}" != "$(cd "${_src}" 2>/dev/null && pwd -P)" ]]; then
        echo "WARNING: ${_src} is not a git checkout; cannot verify it matches the pinned helm-prereqs/doca-platform commit."
        return 0
    fi
    _head="$(git -C "${_src}" rev-parse HEAD 2>/dev/null || true)"
    _pin="$(_pinned_submodule_commit doca-platform)"
    if [[ -z "${_head}" || -z "${_pin}" ]]; then
        echo "WARNING: could not read ${_src} HEAD or the pinned helm-prereqs/doca-platform commit to compare them."
    elif [[ "${_head}" != "${_pin}" ]]; then
        echo "WARNING: ${_src} HEAD ${_head:0:9} differs from the pinned helm-prereqs/doca-platform commit ${_pin:0:9}."
    fi
}

# Prints a number that orders the MAJOR.MINOR.PATCH release at the start of
# version $1, or nothing when $1 does not start with one.
_dpf_release_key() {
    local _re='^v?([0-9]+)\.([0-9]+)\.([0-9]+)'
    [[ "$1" =~ ${_re} ]] || return 0
    printf '%d%05d%05d\n' "$((10#${BASH_REMATCH[1]}))" "$((10#${BASH_REMATCH[2]}))" "$((10#${BASH_REMATCH[3]}))"
}

# Prints the prerelease of the version at the start of $1 (the part between the
# release and any build metadata), or nothing when it has none.
_dpf_prerelease() {
    local _re='^v?[0-9]+\.[0-9]+\.[0-9]+-([0-9A-Za-z.-]+)'
    [[ "$1" =~ ${_re} ]] || return 0
    printf '%s\n' "${BASH_REMATCH[1]}"
}

# Whether reported version $1 is at or above the release at the start of image
# tag $2. A prerelease of that release counts as below it unless $2 carries the
# same prerelease. Prereleases are compared by equality, not ordered. Holds
# when either side does not start with a release.
_dpf_version_at_floor() {
    local _have _floor
    _have="$(_dpf_release_key "$1")"
    _floor="$(_dpf_release_key "$2")"
    [[ -n "${_have}" && -n "${_floor}" ]] || return 0
    if (( 10#${_have} != 10#${_floor} )); then
        (( 10#${_have} > 10#${_floor} ))
        return
    fi
    [[ -z "$(_dpf_prerelease "$1")" || "$(_dpf_prerelease "$1")" == "$(_dpf_prerelease "$2")" ]]
}

# Waits until the DPFOperatorConfig reports the version its operator deploys.
# The operator records status.targetVersion when it starts and sets
# status.version when its components are deployed. carbide-api reads
# status.version once at startup. Until an upgraded operator has recorded its
# target, both fields hold the previous version, so a version older than the
# release in the operator image tag, or a prerelease of that release that the
# tag does not carry, does not end the wait. Each read has a request timeout,
# so a hung API request cannot block the wait indefinitely.
#   $1 timeout in seconds   $2 operator image tag
_wait_for_dpf_operator_version() {
    local _deadline=$(( $(date +%s) + $1 )) _floor _status _version="" _target=""
    _floor="$(_dpf_release_key "$2")"
    echo "Waiting up to ${1}s for the DPF operator to report its version..."
    [[ -n "${_floor}" ]] \
        || echo "  Image tag $2 does not start with a release, so this wait cannot tell a pending operator upgrade from the previous version."
    while true; do
        _status="$(kubectl get dpfoperatorconfig dpfoperatorconfig -n dpf-operator-system \
            --request-timeout=20s \
            -o jsonpath='{.status.version}|{.status.targetVersion}' 2>/dev/null || true)"
        IFS='|' read -r _version _target <<< "${_status}"
        if [[ -n "${_version}" && "${_version}" == "${_target}" ]] \
            && _dpf_version_at_floor "${_version}" "$2"; then
            echo "DPF operator version: ${_version}"
            return 0
        fi
        (( $(date +%s) < _deadline )) || break
        sleep 10
    done
    echo "Error: the DPFOperatorConfig does not report the operator from image tag $2: status.version is '${_version:-<unset>}', status.targetVersion is '${_target:-<unset>}'." >&2
    if [[ -n "${_version}" && "${_version}" == "${_target}" ]]; then
        # Only the version floor from the image tag holds back an equal pair.
        if [[ "$(_dpf_release_key "${_version}")" == "${_floor}" ]]; then
            echo "  ${_version} is the release in image tag $2 with a suffix that the tag does not carry, and the operator has recorded no other target." >&2
            echo "  NICo Core does not start on a prerelease of the DPF release that it requires." >&2
            echo "  The operator reports the TAG it was built with. Use an operator image built with a plain release TAG, such as TAG=${_version%%-*}, and push it under an image tag that the cluster has not run, so that the rerun replaces the running operator pod." >&2
            echo "  Set NICO_DPF_IMAGE_TAG to that image tag, then run setup.sh again." >&2
            echo "  This stop does not need clean.sh, which removes the whole installation." >&2
            return 1
        fi
        echo "  ${_version} is older than the release in image tag $2, and the operator has recorded no other target." >&2
        echo "  The operator reports the TAG it was built with. For an image built with TAG=${_version}, use an image tag that does not start with a later release." >&2
    fi
    echo "  Conditions that are not True:" >&2
    kubectl get dpfoperatorconfig dpfoperatorconfig -n dpf-operator-system \
        --request-timeout=20s \
        -o jsonpath='{range .status.conditions[?(@.status!="True")]}{.type}: {.status}/{.reason}{"\n"}{.message}{"\n"}{end}' \
        | sed 's/^/    /' >&2 || true
    echo "  Resolve what is reported above, then run setup.sh again." >&2
    echo "  This stop does not need clean.sh, which removes the whole installation." >&2
    return 1
}

# ---------------------------------------------------------------------------
# 5b. DPF (DOCA Platform Framework) — optional DPU provisioning stack.
#     Needs StorageClass (1), MetalLB (1c), cert-manager (2). Must complete
#     BEFORE NICo Core (6): carbide-api reads [dpf] config at startup only and
#     expects the dpu.nvidia.com CRDs, the operator, DPFOperatorConfig, and
#     DPUCluster to already exist; the core chart's nico-api-dpf Role also
#     targets the dpf-operator-system namespace created here.
#     See docs/manuals/dpf.md for the full background.
# ---------------------------------------------------------------------------
# Remove credentials left by an obsolete two-phase DPF bootstrap that was
# interrupted before its EXIT trap could run. The old Job must be gone before
# its source Secrets so no surviving pod keeps either credential in memory.
_cleanup_legacy_dpf_bootstrap_credentials
_LEGACY_DPF_BOOTSTRAP_CLEANED=true

if "${INSTALL_DPF}"; then
    _SETUP_PHASE="[5b] DPF operator stack"
    echo "=== [5b] DPF (DOCA Platform Framework) ==="

    # preflight.sh resolves the DPU cluster CoreDNS upstream. It is empty only
    # when --ignore-preflight-errors skipped that finding. Stop before any DPF
    # change.
    if [[ -z "${_DPF_COREDNS_UPSTREAM:-}" ]]; then
        echo "Error: no resolver for the DPU cluster CoreDNS. Set nico-dhcp.config.kea.hookParameters.nameservers in the core values file or export NICO_DPF_COREDNS_UPSTREAM." >&2
        exit 1
    fi

    # 5b.1 Resolve the doca-platform source before anything touches the cluster,
    #      so a missing or unfetchable pin cannot leave a partial install: an
    #      explicit NICO_DPF_SRC override, or the pinned helm-prereqs/doca-platform
    #      commit (the submodule in a git checkout, a clone of doca-platform.pin
    #      from the packaged chart; same contract as the nv-rms submodule in 5c).
    if [[ -n "${NICO_DPF_SRC}" ]]; then
        _DPF_SRC="${NICO_DPF_SRC}"
        echo "Using local doca-platform source: ${_DPF_SRC}"
    else
        _sync_pinned_submodule doca-platform https://github.com/NVIDIA/doca-platform \
            'NICO_DPF_SRC=<clone>'
        _DPF_SRC="${SCRIPT_DIR}/doca-platform"
    fi
    if [[ ! -d "${_DPF_SRC}/deploy/charts/dpf-operator" ]]; then
        echo "Error: '${_DPF_SRC}' has no deploy/charts/dpf-operator - not a doca-platform checkout."
        exit 1
    fi
    _warn_dpf_source_mismatch "${_DPF_SRC}"

    # 5b.2 Prerequisite operators (Argo CD, Kamaji, maintenance-operator, NFD)
    #      use the versions in helmfile.yaml. All land in dpf-operator-system.
    helmfile sync -l name=argo-cd

    # Kamaji has a cold-start deadlock: its controller requires the 'default'
    # DataStore at boot (--datastore=default), but that DataStore's admission
    # webhook (vdatastore.kb.io, failurePolicy=Fail) is served by the
    # not-yet-running controller — so the DataStore can never be created and
    # the controller crashloops. Break the cycle: attempt the install (creates
    # etcd + controller + webhook, DataStore rejected), relax the datastore
    # webhook to Ignore, create the DataStore out-of-band so the controller can
    # boot, restore the webhook to Fail, then re-sync to reconcile the release.
    if ! helmfile sync -l name=kamaji; then
        echo "kamaji first sync failed (expected DataStore webhook deadlock) — breaking the cycle..."
        _kamaji_wh=kamaji-validating-webhook-configuration
        _kamaji_patch_failurepolicy() {  # $1 = Ignore|Fail
            local _idx
            # `|| true`: if the webhook config is absent (kamaji aborted before Helm
            # created it), pipefail+errexit would otherwise kill setup here, before
            # the empty-_idx tolerance guard below can handle it.
            _idx=$(kubectl get validatingwebhookconfiguration "${_kamaji_wh}" -o json 2>/dev/null \
                | jq -r '.webhooks | to_entries[] | select(.value.name=="vdatastore.kb.io") | .key' || true)
            [[ -z "${_idx}" ]] && return 0
            kubectl patch validatingwebhookconfiguration "${_kamaji_wh}" --type=json \
                -p="[{\"op\":\"replace\",\"path\":\"/webhooks/${_idx}/failurePolicy\",\"value\":\"$1\"}]"
        }
        _kamaji_patch_failurepolicy Ignore
        _KAMAJI_WH_RELAXED=true
        # Create the controller's bootstrap dependencies out-of-band: the
        # cert-manager Issuer + Certificate (so the webhook-server cert issues
        # and the controller container can mount it) and the default DataStore
        # (so the controller doesn't crashloop). The failed first sync aborts
        # at the DataStore CR and may not have created the Issuer (helm's CR
        # apply order is nondeterministic), so we can't rely on its partial
        # state — create all three explicitly, matching the chart.
        echo "Creating the Kamaji Issuer, webhook Certificate, and default DataStore out-of-band..."
        helm template kamaji oci://ghcr.io/nvidia/charts/kamaji --version 1.4.0 \
            -n dpf-operator-system -f operators/values/kamaji.yaml \
            --show-only templates/certmanager_issuer.yaml \
            --show-only templates/certmanager_certificate.yaml \
            --show-only charts/kamaji-etcd/templates/etcd_datastore.yaml | kubectl apply -f -
        echo "Waiting for the kamaji controller to come up (cert issued + DataStore present)..."
        kubectl rollout status deployment/kamaji -n dpf-operator-system --timeout=300s
        # Restore failurePolicy to Fail *before* the reconcile sync. helm's
        # server-side apply only conflicts when it would change a field another
        # manager owns to a different value — setting Fail (what the chart
        # renders) to the already-Fail value is co-ownership, not a conflict.
        _kamaji_patch_failurepolicy Fail
        _KAMAJI_WH_RELAXED=false
        # Reconcile the release to deployed now that the controller backs the
        # webhook and the DataStore exists.
        helmfile sync -l name=kamaji
    fi

    helmfile sync -l name=maintenance-operator
    helmfile sync -l name=node-feature-discovery
    echo "Waiting for DPF prerequisite controllers..."
    kubectl rollout status deployment -n dpf-operator-system \
        -l app.kubernetes.io/name=argocd-repo-server --timeout=300s
    kubectl rollout status statefulset -n dpf-operator-system \
        -l app.kubernetes.io/name=argocd-application-controller --timeout=300s

    # 5b.3 Pull + repo secrets. Idempotent (apply of a dry-run render).
    #      The dpu.nvidia.com/image-pull-secret label makes DPF propagate the
    #      Secret into DPUService image-pull secrets on the DPU cluster.
    if [[ -n "${NICO_DPF_NGC_API_KEY}" ]]; then
        echo "Creating DPF pull and Argo CD repository secrets..."
        # Build the docker-registry secrets off-argv: a kubectl `--docker-password`
        # argument is world-readable via ps / /proc on the host running setup.sh.
        # Feed the token through the builtin printf + a process-substitution file
        # so the NGC key never appears in an exec argument. Same resulting
        # kubernetes.io/dockerconfigjson secret as `kubectl create secret
        # docker-registry` would produce.
        _dpf_docker_secret() {  # secret-name, registry-server, token
            local _n="$1" _srv="$2" _tok="$3" _auth
            _auth="$(printf '%s' "\$oauthtoken:${_tok}" | base64 | tr -d '\n')"
            kubectl create secret generic "${_n}" \
                --namespace dpf-operator-system \
                --type=kubernetes.io/dockerconfigjson \
                --from-file=.dockerconfigjson=<(printf \
                    '{"auths":{"%s":{"username":"$oauthtoken","password":"%s","auth":"%s"}}}' \
                    "${_srv}" "${_tok}" "${_auth}") \
                --dry-run=client -o yaml | kubectl apply -f -
        }
        _dpf_docker_secret dpf-pull-secret  nvcr.io "${NICO_DPF_NGC_API_KEY}"
        _dpf_docker_secret nico-pull-secret nvcr.io "${NICO_DPF_NICO_NGC_API_KEY}"
        kubectl label secret dpf-pull-secret nico-pull-secret \
            -n dpf-operator-system dpu.nvidia.com/image-pull-secret="" --overwrite
        # Argo CD helm repository secrets (argocd.argoproj.io/secret-type label
        # is how Argo CD discovers them). URLs must not end with '/'.
        _dpf_argo_repo_secret() {  # name, repo-name, url, extra literals...
            local _name="$1" _repo="$2" _url="$3"; shift 3
            kubectl create secret generic "${_name}" \
                --namespace dpf-operator-system \
                --from-literal=name="${_repo}" \
                --from-literal=url="${_url}" \
                --from-literal=type=helm \
                --from-literal=username='$oauthtoken' \
                --from-file=password=<(printf '%s' "${NICO_DPF_NGC_API_KEY}") \
                "$@" \
                --dry-run=client -o yaml | kubectl apply -f -
            kubectl label secret "${_name}" -n dpf-operator-system \
                argocd.argoproj.io/secret-type=repository --overwrite
        }
        # These repo-secret URLs must EXACTLY match the helm_repo_url carbide-api
        # requests when deploying each DPUService (its [dpf.services.*] defaults,
        # crates/api-core/src/dpf_services.rs), or Argo CD can't match the repo
        # and the private chart pull fails. Override in lockstep with
        # [dpf.services.*] when you mirror the charts.
        _dpf_argo_repo_secret ngc-doca-oci-helm nvidia-doca-oci \
            "${NICO_DPF_HELM_REPO_OCI:-nvcr.io/nvidia/doca}" \
            --from-literal=enableOCI=true
        _dpf_argo_repo_secret ngc-doca-https-helm nvidia-doca-https \
            "${NICO_DPF_HELM_REPO_HTTPS:-https://helm.ngc.nvidia.com/nvidia/doca}"
        _dpf_argo_repo_secret ngc-carbide-https-helm nvidia-carbide-https \
            "${NICO_DPF_HELM_REPO_CARBIDE:-https://helm.ngc.nvidia.com/0837451325059433/carbide-dev}"
    else
        echo "NICO_DPF_NGC_API_KEY / REGISTRY_PULL_SECRET not set — skipping DPF pull"
        echo "and Argo CD repository secrets (air-gapped or pre-loaded registry)."
    fi
    # hbn-user-password: random local FRR credential for the HBN DPUService;
    # generate only when absent so re-runs don't rotate it.
    if ! kubectl get secret hbn-user-password -n dpf-operator-system &>/dev/null; then
        kubectl create secret generic hbn-user-password \
            --namespace dpf-operator-system \
            --from-file=password=<(LC_ALL=C tr -dc 'a-z0-9' < /dev/urandom | head -c 10)
    fi
    kubectl label secret hbn-user-password -n dpf-operator-system \
        dpu.nvidia.com/image-pull-secret="" --overwrite

    # 5b.4 cert-manager approver policy. Only needed (and only appliable) when
    #      the cluster runs approver-policy; our stock cert-manager does not
    #      (built-in approver auto-approves — operators/values/cert-manager.yaml).
    if kubectl get crd certificaterequestpolicies.policy.cert-manager.io &>/dev/null; then
        echo "approver-policy detected — applying DPF CertificateRequestPolicy..."
        kubectl apply -f operators/dpf/cert-manager-policy.yaml
    else
        echo "approver-policy not installed — built-in cert-manager approver auto-approves; skipping CertificateRequestPolicy."
    fi

    # 5b.5 DPF operator chart from the source. NICo overrides (docs/manuals/dpf.md
    #      §2): NodeFeatureRules off because NFD labels nodes via its own config
    #      (PCI class 0200). The in-repo source chart ships EMPTY
    #      controllerManager.image (CI stamps it when publishing to NGC), so we
    #      set it explicitly - matching the published nvidia/doca chart. Repo and
    #      tag are overridable. The tag defaults to dpf-versions.toml.
    #      Image pull secret: the GA nvidia/doca images are PUBLIC, so by default
    #      the operator pulls them anonymously. Attaching a registry-scoped
    #      secret that lacks nvidia/doca entitlement makes nvcr.io 403 the pull
    #      (kubelet does not fall back to anonymous). Set NICO_DPF_IMAGE_PULL_SECRET
    #      only when the DPF/DOCA images live in a private registry/mirror.
    _dpf_op_pull_args=()
    if [[ -n "${NICO_DPF_IMAGE_PULL_SECRET:-}" ]]; then
        _dpf_op_pull_args+=(--set "imagePullSecrets[0].name=${NICO_DPF_IMAGE_PULL_SECRET}")
    fi
    helm upgrade --install dpf-operator \
        "${_DPF_SRC}/deploy/charts/dpf-operator" \
        --namespace dpf-operator-system \
        --set "enableNodeFeatureRules=false" \
        ${_dpf_op_pull_args[@]+"${_dpf_op_pull_args[@]}"} \
        --set "controllerManager.image.repository=${NICO_DPF_IMAGE_REPO}" \
        --set "controllerManager.image.tag=${NICO_DPF_IMAGE_TAG}" \
        --wait --timeout 600s
    kubectl wait --for=condition=Available deployment/dpf-operator-controller-manager \
        -n dpf-operator-system --timeout=300s
    echo "DPF operator ready"

    # 5b.6 Operator-level CRs. carbide-api only reads/patches these — they must
    #      be created here (its SDK creates BFB/DPUFlavor/DPUDeployment itself
    #      at startup, but never DPFOperatorConfig or DPUCluster).
    if [[ -z "${NICO_DPF_K8S_API_VIP:-}" ]]; then
        # Prefer the API DNS name: OpenShift kube-apiserver serving certs carry no
        # IP SAN for the VIP, so a bare IP baked into the dpu-agent bootstrap
        # kubeconfig fails the zero-trust TLS handshake. The lookup is optional —
        # on non-OpenShift clusters the resource does not exist and must leave
        # the value empty so the Endpoints fallback below runs.
        NICO_DPF_K8S_API_VIP="$(kubectl get infrastructures.config.openshift.io cluster \
            -o jsonpath='{.status.apiServerURL}' 2>/dev/null \
            | sed -E 's#^[a-zA-Z]+://([^:/]+).*#\1#')" || true
        if [[ -n "${NICO_DPF_K8S_API_VIP}" ]]; then
            echo "NICO_DPF_K8S_API_VIP not set — derived ${NICO_DPF_K8S_API_VIP} from the cluster apiServerURL."
        else
            NICO_DPF_K8S_API_VIP="$(kubectl get endpoints kubernetes -n default \
                -o jsonpath='{.subsets[0].addresses[0].ip}')"
            echo "NICO_DPF_K8S_API_VIP not set — derived ${NICO_DPF_K8S_API_VIP} from the kubernetes Endpoints."
        fi
        echo "  NOTE: this must be reachable FROM THE DPUs; override if the derived address is not."
    fi
    if [[ -z "${NICO_DPF_K8S_API_PORT:-}" ]]; then
        NICO_DPF_K8S_API_PORT="$(kubectl get endpoints kubernetes -n default \
            -o jsonpath='{.subsets[0].ports[0].port}')"
    fi
    # Pin the BFB-registry HTTPS NodePort so the derived registry address below is
    # deterministic: v30 otherwise allocates a random NodePort when it creates the
    # bfb-registry Service — after this config is applied — while the provisioning
    # controller needs a complete loadBalancerAddress in this same apply. DPF v30
    # records the port in the bfb-registry-nodeport ConfigMap; pre-creating the
    # ConfigMap pins the value (pinnedHTTPSNodePort).
    # A failed read is not proof of absence: a transient API error must not let
    # the create below overwrite an existing customized port. Only NotFound
    # proves absence, and the create is create-only — a racing creator yields
    # AlreadyExists and keeps their port instead of applying 31913 over it.
    # Any other read or create failure stops setup: without the pin the derived
    # (or an explicit) registry address on 31913 can target an unpinned, random
    # port.
    if _PIN_ERR="$(kubectl -n dpf-operator-system get configmap bfb-registry-nodeport 2>&1)"; then
        : # exists — reuse its port
    elif grep -qiE "not ?found|no such" <<<"${_PIN_ERR}"; then
        if _CREATE_OUT="$(kubectl -n dpf-operator-system create configmap bfb-registry-nodeport \
            --from-literal=https=31913 2>&1)"; then
            echo "Pinned the BFB-registry HTTPS NodePort to 31913 (bfb-registry-nodeport ConfigMap)."
        elif grep -qiE "already ?exists" <<<"${_CREATE_OUT}"; then
            echo "bfb-registry-nodeport appeared meanwhile; keeping its existing port."
        else
            echo "ERROR: could not create the bfb-registry-nodeport ConfigMap: ${_CREATE_OUT}" >&2
            echo "  The NodePort pin is required for the registry address; re-run setup." >&2
            exit 1
        fi
    else
        echo "ERROR: could not read the bfb-registry-nodeport ConfigMap; refusing to overwrite it. Re-run setup." >&2
        exit 1
    fi
    if [[ -z "${NICO_DPF_BFB_REGISTRY_LB:-}" ]]; then
        # Explicit registry address: the provisioning controller otherwise derives
        # the registry URL from kubernetesAPIServerVIP and rejects a DNS name there
        # ("must be a non-empty IP"). The port matters: without it the BMC is sent
        # to port 443 of the node IP, which on OpenShift is the ingress router —
        # neither the registry nor a certificate the BMC trusts. Derive both parts
        # through checked lookups so a failure stops setup instead of rendering a
        # partial address.
        # Dual-stack nodes carry several InternalIP entries; kubectl prints them
        # all — take the first so the address composes into one URL.
        _BFB_NODE_IP="$(kubectl get nodes \
            -o jsonpath='{.items[0].status.addresses[?(@.type=="InternalIP")].address}' \
            | awk '{print $1}')"
        _BFB_NODE_PORT="$(kubectl -n dpf-operator-system get configmap bfb-registry-nodeport \
            -o jsonpath='{.data.https}')"
        if [[ -z "${_BFB_NODE_IP}" || -z "${_BFB_NODE_PORT}" ]]; then
            echo "ERROR: could not derive the BFB-registry address (node IP: '${_BFB_NODE_IP:-}', port: '${_BFB_NODE_PORT:-}'); set NICO_DPF_BFB_REGISTRY_LB explicitly." >&2
            exit 1
        fi
        NICO_DPF_BFB_REGISTRY_LB="https://${_BFB_NODE_IP}:${_BFB_NODE_PORT}"
        echo "NICO_DPF_BFB_REGISTRY_LB not set — derived ${NICO_DPF_BFB_REGISTRY_LB}."
    fi
    export NICO_DPF_K8S_API_VIP NICO_DPF_K8S_API_PORT NICO_DPF_BFB_REGISTRY_LB
    export NICO_DPF_DPU_INTERFACE NICO_DPF_DPU_CLUSTER_VIP
    export NICO_DPF_CP_LABEL_VALUE="${NICO_DPF_CP_LABEL_VALUE:-}"
    # preflight.sh resolves the CoreDNS upstream into _DPF_COREDNS_UPSTREAM.
    echo "DPU cluster CoreDNS upstream: ${_DPF_COREDNS_UPSTREAM}"
    NICO_DPF_COREDNS_UPSTREAM="${_DPF_COREDNS_UPSTREAM}" \
        envsubst '${NICO_DPF_K8S_API_VIP} ${NICO_DPF_K8S_API_PORT} ${NICO_DPF_BFB_REGISTRY_LB} ${NICO_DPF_COREDNS_UPSTREAM}' \
        < operators/dpf/dpfoperatorconfig.yaml.tmpl | kubectl apply -f -
    envsubst '${NICO_DPF_DPU_INTERFACE} ${NICO_DPF_DPU_CLUSTER_VIP} ${NICO_DPF_CP_LABEL_VALUE}' \
        < operators/dpf/dpucluster.yaml.tmpl | kubectl apply -f -
    if [[ -n "${NICO_DPF_METALLB_POOL:-}" ]]; then
        export NICO_DPF_METALLB_POOL
        envsubst '${NICO_DPF_METALLB_POOL} ${NICO_DPF_DPU_CLUSTER_VIP}' \
            < operators/dpf/dpu-cluster-vip-service.yaml.tmpl | kubectl apply -f -
    else
        echo "NICO_DPF_METALLB_POOL not set — skipping the DPU cluster VIP LoadBalancer Service."
        echo "  Ensure ${NICO_DPF_DPU_CLUSTER_VIP} is routable from the DPUs by other means."
    fi

    # 5b.7 Operator version. Core must not deploy before the operator reports
    #      the version it installed.
    _wait_for_dpf_operator_version 600 "${NICO_DPF_IMAGE_TAG}"

    # 5b.8 Readiness - WARN only. Kamaji TenantControlPlane bring-up can take
    #      minutes and depends on VIP routability that this script can't verify.
    echo "Waiting up to 300s for the DPU cluster control plane (non-fatal)..."
    _dpf_deadline=$(( $(date +%s) + 300 ))
    until [[ "$(kubectl get dpucluster carbide-dpf-cluster -n dpf-operator-system \
                -o jsonpath='{.status.phase}' 2>/dev/null)" == "Ready" ]]; do
        if (( $(date +%s) >= _dpf_deadline )); then
            echo "WARNING: DPUCluster carbide-dpf-cluster is not Ready yet. Continuing —"
            echo "  check it later with: kubectl get dpucluster,tenantcontrolplane -n dpf-operator-system"
            break
        fi
        sleep 10
    done

    # 5b.9 Core is deployed with [dpf] enabled after these prerequisites exist.
    #      carbide-api can initialize DPF without the site-wide BMC root and
    #      retries every 60 seconds until it creates bmc-shared-password.
    echo "DPF stack installed (Core will start with carbide-api DPF enabled in phase 6)"
else
    echo "Skipping DPF operator installation (--skip-dpf / NICO_SKIP_DPF=true)."
fi

if ! "${SKIP_CORE}"; then
    # Create imagepullsecret in nico-system so the API migrate hook can pull its
    # image. The hook runs before chart resources are created, so this must exist
    # before helm install — not as a post-install manual step.
    # Skipped when REGISTRY_PULL_SECRET is unset (air-gapped / pre-loaded registry).
    if [[ -n "${REGISTRY_PULL_SECRET:-}" ]]; then
        _registry_server="${NICO_IMAGE_REGISTRY%%/*}"
        echo "Creating imagepullsecret in nico-system (server: ${_registry_server})..."
        kubectl create secret docker-registry imagepullsecret \
            --namespace nico-system \
            --docker-server="${_registry_server}" \
            --docker-username="${REGISTRY_PULL_USERNAME:-\$oauthtoken}" \
            --docker-password="${REGISTRY_PULL_SECRET}" \
            --dry-run=client -o yaml | kubectl apply -f -
    else
        echo "REGISTRY_PULL_SECRET not set — skipping imagepullsecret creation (air-gapped or pre-loaded registry)."
    fi
fi

# ---------------------------------------------------------------------------
# 5c. RMS (NVIDIA Rack Manager Service) — optional rack-management backend.
#     nico-api's chart defaults already dial rms-api-server.rack-manager.svc
#     :8801 with component-manager backends set to rms; this phase provides
#     that server. Needs nico-pg-cluster + ESO (5: the rms database, user, and
#     rms-db-eso sync are created by nico-prereqs when NICO_INSTALL_RMS=true)
#     and the site-issuer ClusterIssuer (2) for the mTLS certificate.
#     Runs before Core (6) only so rack operations work as soon as Core is up;
#     Core's RMS client is lazy and tolerates RMS arriving later.
# ---------------------------------------------------------------------------
if "${INSTALL_RMS}"; then
    _SETUP_PHASE="[5c] Rack Manager Service"
    echo ""
    echo "=== [5c] RMS (Rack Manager Service) ==="

    # 5c.1 Resolve the chart before anything touches the cluster: an explicit
    #      NICO_RMS_CHART override, or the pinned helm-prereqs/nv-rms git
    #      submodule. Airgapped hosts clone nv-rms out-of-band and point
    #      NICO_RMS_CHART at it.
    if [[ -n "${NICO_RMS_CHART}" ]]; then
        _RMS_CHART="${NICO_RMS_CHART}"
        echo "Using local rack-manager chart: ${_RMS_CHART}"
    else
        _sync_pinned_submodule nv-rms https://github.com/dsx-ai-factory/nv-rms \
            'NICO_RMS_CHART=<clone>/helm'
        _RMS_CHART="${SCRIPT_DIR}/nv-rms/helm"
    fi

    # 5c.2 Namespace. Created here (not by the chart) so the pull secret and
    #      the ESO credential sync have somewhere to land before helm runs.
    #      The rms-db-eso ClusterExternalSecret selects it by metadata.name.
    kubectl create namespace "${_RMS_NS}" --dry-run=client -o yaml \
        | kubectl apply -f -

    # 5c.3 Image pull secret. Same off-argv construction as the DPF secrets:
    #      the NGC key must never appear in an exec argument.
    if [[ -n "${NICO_RMS_NGC_API_KEY}" ]]; then
        # Scope the credential to the registry the image actually pulls from
        # (a mirror override included), and honor REGISTRY_PULL_USERNAME -
        # kubelet matches pull secrets by registry host, so an nvcr.io-only
        # entry is useless for a mirror.
        _rms_registry="${NICO_RMS_IMAGE_REPO%%/*}"
        _rms_pull_user="${REGISTRY_PULL_USERNAME:-\$oauthtoken}"
        echo "Creating rms-pull-secret in ${_RMS_NS} (registry: ${_rms_registry})..."
        _rms_auth="$(printf '%s' "${_rms_pull_user}:${NICO_RMS_NGC_API_KEY}" | base64 | tr -d '\n')"
        kubectl create secret generic rms-pull-secret \
            --namespace "${_RMS_NS}" \
            --type=kubernetes.io/dockerconfigjson \
            --from-file=.dockerconfigjson=<(printf \
                '{"auths":{"%s":{"username":"%s","password":"%s","auth":"%s"}}}' \
                "${_rms_registry}" "${_rms_pull_user}" "${NICO_RMS_NGC_API_KEY}" "${_rms_auth}") \
            --dry-run=client -o yaml | kubectl apply -f -
        unset _rms_auth
    else
        echo "NICO_RMS_NGC_API_KEY not set - skipping rms-pull-secret (mirror or pre-loaded registry)."
    fi

    # 5c.4 Wait for the ESO-synced DB credentials. The rms database/user are
    #      declared on nico-pg-cluster by nico-prereqs (phase 5); the Zalando
    #      operator mints the credentials Secret and rms-db-eso projects it here.
    echo "Waiting for RMS DB credentials..."
    _rms_creds_ok=false
    for _rms_i in $(seq 1 36); do
        if kubectl get secret rms.nico.nico-pg-cluster.credentials \
            -n "${_RMS_NS}" &>/dev/null; then
            _rms_creds_ok=true
            break
        fi
        echo "  credentials not yet synced (${_rms_i}/36) — retrying in 5s..."
        sleep 5
    done
    if [[ "${_rms_creds_ok}" == "false" ]]; then
        echo "Error: rms.nico.nico-pg-cluster.credentials never appeared in ${_RMS_NS}."
        echo "  → Check 'kubectl describe clusterexternalsecret rms-db-eso' and that the"
        echo "    Zalando operator created the rms user (kubectl get secret -n postgres | grep rms)."
        echo "  → Confirm nico-prereqs synced with NICO_INSTALL_RMS=true (phase 5 of this run)."
        exit 1
    fi
    echo "RMS DB credentials ready"

    # 5c.5 Install. No --wait: the pod cannot start until cert-manager writes
    #      the TLS Secret, so waiting is done explicitly below where each
    #      failure mode gets its own message instead of a generic helm timeout.
    NICO_RMS_CMD=(
        helm upgrade --install rack "${_RMS_CHART}"
        --namespace "${_RMS_NS}"
        -f "${SCRIPT_DIR}/values/rms.yaml"
        # The chart renders into .Values.namespace, not the -n flag; set both.
        --set "namespace=${_RMS_NS}"
        --set-string "apiServer.image.repository=${NICO_RMS_IMAGE_REPO}"
        --set-string "global.image.tag=${NICO_RMS_IMAGE_TAG}"
    )
    # values/rms.yaml names site-issuer (phase 2). Without Vault, pin it with
    # its kind and group like the Core, Flow, and site-agent issuers, so a
    # site copy of the file that still names vault-nico-issuer keeps working.
    _RMS_ISSUER="site-issuer"
    if ! "${INSTALL_VAULT}"; then
        NICO_RMS_CMD+=(
            --set "certificates.issuerRef.name=${_RMS_ISSUER}"
            --set "certificates.issuerRef.kind=ClusterIssuer"
            --set "certificates.issuerRef.group=cert-manager.io"
        )
    fi
    [[ -n "${NICO_RMS_NGC_API_KEY}" ]] && \
        NICO_RMS_CMD+=(--set "global.imagePullSecrets[0].name=rms-pull-secret")
    "${WITH_OBSERVABILITY}" && \
        NICO_RMS_CMD+=(--set "apiServer.serviceMonitor.enabled=true")
    echo "Installing rack-manager helm chart..."
    "${NICO_RMS_CMD[@]}"

    # 5c.6 Certificate first: issuance is async, and the deployment sits in
    #      ContainerCreating until the Secret exists.
    echo "Waiting for the RMS API server certificate..."
    kubectl wait --for=condition=Ready certificate/rms-api-server-certificate \
        -n "${_RMS_NS}" --timeout=180s

    # The RMS binary refuses to start unless ca.crt is present in the TLS
    # Secret (it is the client-CA for mTLS), so verify it here with a targeted
    # message rather than letting the pod crashloop.
    if [[ -z "$(kubectl get secret rms-api-server-certificate \
            -n "${_RMS_NS}" -o jsonpath='{.data.ca\.crt}' 2>/dev/null)" ]]; then
        echo "Error: the issued Secret rms-api-server-certificate has no ca.crt."
        echo "  → RMS requires ca.crt as the mTLS client CA and will not start without it."
        echo "  → Check the ${_RMS_ISSUER} CA chain configuration, or pre-create a"
        echo "    Secret with tls.crt/tls.key/ca.crt and set apiServer.tls.existingSecret."
        exit 1
    fi

    echo "Waiting for rms-api-server rollout..."
    kubectl rollout status deployment/rms-api-server \
        -n "${_RMS_NS}" --timeout=300s
    echo "RMS ready: rms-api-server.${_RMS_NS}.svc.cluster.local:8801"
else
    echo ""
    echo "=== [5c] RMS (Rack Manager Service) ==="
    echo "Skipped (RMS disabled via --skip-rms / NICO_SKIP_RMS / NICO_INSTALL_RMS=false)."
fi

# ---------------------------------------------------------------------------
# NICo Core
# ---------------------------------------------------------------------------
_CORE_INSTALLED_THIS_RUN=false
if "${SKIP_CORE}"; then
    echo "=== [6/6] NICo Core ==="
    echo "Skipped (--skip-core flag set)."
else
    _CORE_VALUES_FILE="${CORE_VALUES:-${SCRIPT_DIR}/values/nico-core.yaml}"
    _CORE_VALUES_ARG="${CORE_VALUES:-helm-prereqs/values/nico-core.yaml}"

    if "${INSTALL_DPF}"; then
        # Render one DPF-enabled values file. local_first/backend may start
        # without the site-wide BMC root. carbide-api then retries every 60 s
        # until it creates bmc-shared-password, and DPUDevice registration that
        # uses the shared password waits for it. Authoritative local mode
        # requires version 0 before startup when v0 is current or the current
        # target cannot be resolved.
        _DPF_VALUES="$(mktemp -t nico-core-dpf.XXXXXX)"
        if [[ -n "${CORE_VALUES}" ]]; then
            # --core-values is expected to carry a [dpf] block with enabled=true.
            cp "${_CORE_VALUES_FILE}" "${_DPF_VALUES}"
        else
            # default file: the [dpf] block ships '#dpf# '-commented; uncomment it.
            sed -E 's/^([[:space:]]*)#dpf# ?/\1/' "${_CORE_VALUES_FILE}" > "${_DPF_VALUES}"
        fi

        # Inject per-service chart-version overrides into the rendered values.
        # These let operators (and QA) pin NICo-owned DPF service charts to a
        # published version when testing a dev/PR image whose baked-in version
        # does not exist in the registry.
        _dpf_inject_service_overrides() {
            local file="$1"
            # Build the extra TOML fragment. The [[ ]] && pattern is intentionally
            # avoided: with set -euo pipefail, [[ -n "" ]] returns 1 and the whole
            # compound expression exits non-zero, aborting the script even when no
            # override is needed. Use if-then to keep exit-code semantics clean.
            local _extra=""
            if [[ -n "${NICO_DPF_DPU_AGENT_CHART_VERSION}" ]]; then
                _extra+="$(printf '\n[dpf.services.dpu_agent]\nhelm_version = "%s"\n' "${NICO_DPF_DPU_AGENT_CHART_VERSION}")"
            fi
            if [[ -n "${NICO_DPF_FMDS_CHART_VERSION}" ]]; then
                _extra+="$(printf '\n[dpf.services.fmds]\nhelm_version = "%s"\n' "${NICO_DPF_FMDS_CHART_VERSION}")"
            fi
            if [[ -n "${NICO_DPF_DHCP_SERVER_CHART_VERSION}" ]]; then
                _extra+="$(printf '\n[dpf.services.dhcp_server]\nhelm_version = "%s"\n' "${NICO_DPF_DHCP_SERVER_CHART_VERSION}")"
            fi
            if [[ -n "${NICO_DPF_OTEL_CHART_VERSION}" ]]; then
                _extra+="$(printf '\n[dpf.services.otel]\nhelm_version = "%s"\n' "${NICO_DPF_OTEL_CHART_VERSION}")"
            fi
            [[ -z "${_extra}" ]] && return 0

            # The overrides are TOML that must live INSIDE the nicoApiSiteConfig
            # YAML literal block scalar, not appended at file level. Appending raw
            # TOML at the YAML file level produces invalid YAML (helm reports
            # "could not find expected ':'"). The nicoApiSiteConfig block uses
            # 6-space indentation; we insert the extra TOML lines with that same
            # indent immediately before the first line that drops below it (which
            # ends the YAML literal block scalar).
            # Write the indented TOML lines to a temp file — awk -v cannot
            # hold newlines so we pass a filename instead.
            local _inject_file
            _inject_file="$(mktemp)"
            printf '%s' "${_extra}" | sed 's/^/      /' > "${_inject_file}"
            awk -v inject_file="${_inject_file}" '
                /^    nicoApiSiteConfig:/ { in_block=1; print; next }
                # Stay in block on 6-space-indented content OR blank/whitespace-
                # only lines (YAML literal block scalars allow blank lines as
                # part of the content; only a non-blank line at lower indentation
                # terminates the block).
                in_block && (/^      / || /^[[:space:]]*$/) { print; next }
                in_block {
                    while ((getline line < inject_file) > 0) print line
                    close(inject_file)
                    in_block=0
                    print; next
                }
                { print }
                END {
                    if (in_block) {
                        while ((getline line < inject_file) > 0) print line
                        close(inject_file)
                    }
                }
            ' "${file}" > "${file}.tmp" && mv "${file}.tmp" "${file}"
            rm -f "${_inject_file}"
        }
        _dpf_inject_service_overrides "${_DPF_VALUES}"

        # Guard against a silent no-op: if the rendered values don't enable
        # [dpf] (e.g. --core-values with no/commented [dpf] block, or an inline
        # [dpf] table the check can't read), setup would falsely report success
        # while carbide-api runs without DPF. Fail early with an actionable
        # message.
        _dpf_site_enabled() {   # prints the [dpf] section's `enabled` value, or "absent"
            awk '
                /^[[:space:]]*\[[^]]+\][[:space:]]*$/ { indpf = ($0 ~ /^[[:space:]]*\[dpf\][[:space:]]*$/) ? 1 : 0 }
                indpf==1 && /^[[:space:]]*enabled[[:space:]]*=/ {
                    # Anchor to the FIRST "=" (the key/value separator); a greedy
                    # ".*=" would read a trailing comment like "# default=true".
                    v=$0; sub(/^[^=]*=[[:space:]]*/,"",v); sub(/[[:space:]].*/,"",v); print v; found=1; exit
                }
                END { if (!found) print "absent" }
            ' "$1"
        }
        if [[ "$(_dpf_site_enabled "${_DPF_VALUES}")" != "true" ]]; then
            echo "Error: DPF is enabled (the default), but the site config has no '[dpf]' table with"
            echo "  'enabled = true' on its own line."
            if [[ -n "${CORE_VALUES}" ]]; then
                echo "  Add a [dpf] block (enabled = true, docker_image_pull_secret = \"nico-pull-secret\")"
                echo "  to ${CORE_VALUES}, or pass --skip-dpf. See docs/manuals/dpf.md §3.5."
            else
                echo "  The default values/nico-core.yaml [dpf] block appears to have been removed."
            fi
            exit 1
        fi
        _CORE_VALUES_ARG="${_DPF_VALUES}"
    else
        # Core defaults DPF on; skipping its operator must explicitly opt out unless the site
        # already sets dpf.enabled. Reuse the rendered-values cleanup on exit.
        _DPF_VALUES="$(mktemp -t nico-core-skip-dpf.XXXXXX)"
        python3 "${SCRIPT_DIR}/render-skip-dpf-values.py" "${_CORE_VALUES_FILE}" "${_DPF_VALUES}"
        _CORE_VALUES_ARG="${_DPF_VALUES}"
    fi

    NICO_CORE_CMD=(
        helm upgrade --install nico ./helm
        --namespace nico-system
        -f "${_CORE_VALUES_ARG}"
        --set-string "global.image.repository=${NICO_IMAGE_REGISTRY}/${NICO_CORE_IMAGE_NAME}"
        --set-string "global.image.tag=${NICO_CORE_IMAGE_TAG}"
        --timeout 600s --wait
    )
    if ! "${INSTALL_VAULT}"; then
        # Without Vault there is no vault-nico-issuer and nico-api must not
        # build a Vault client: every service certificate comes from the
        # cert-manager CA issuer site-issuer (pinned with its kind and group,
        # so a values file naming another kind cannot point the name at a
        # namespaced Issuer that does not exist), Scout, DPU, and UFM certificates
        # go through cert-manager CertificateRequests (both flags are needed,
        # whatever the site config says about InfiniBand), and the nico-api
        # chart renders no Vault env or ConfigMap. preflight.sh checked the
        # Core values against this contract (check-vault-free.py).
        NICO_CORE_CMD+=(
            --set "global.certificate.issuerRef.name=site-issuer"
            --set "global.certificate.issuerRef.kind=ClusterIssuer"
            --set "global.certificate.issuerRef.group=cert-manager.io"
            --set "global.certificate.useCertManager=true"
            --set "global.certificate.useCertManagerUfm=true"
            --set "nico-api.vault.enabled=false"
        )
    fi
    if "${INSTALL_DPF}"; then
        # Create the nico-api-dpf Role/RoleBinding in dpf-operator-system so
        # carbide-api can manage DPF CRs (chart template dpf-rbac.yaml).
        NICO_CORE_CMD+=(--set "nico-api.dpf.rbacCreate=true")
    elif _current_core_uses_setup_bmc_v0_secret; then
        # `--skip-dpf` controls DPF installation; it must not silently remove
        # a credential mount already used by Core. Preserve only the exact
        # active setup configuration, not a merely existing Secret that Core
        # has never adopted. Do this before rendering the manual command too.
        _BMC_V0_BOOTSTRAP_ENABLED=true
        echo "Preserving installed setup-managed site-wide BMC version-0 configuration"
    else
        _current_bmc_rc=$?
        if (( _current_bmc_rc != 1 )); then
            exit "${_current_bmc_rc}"
        fi
    fi
    if "${_BMC_V0_BOOTSTRAP_ENABLED}"; then
        _append_bmc_v0_core_values
    fi
    _NICO_CORE_CMD_DISPLAY=""
    for _arg in "${NICO_CORE_CMD[@]}"; do
        printf -v _quoted_arg '%q' "${_arg}"
        _NICO_CORE_CMD_DISPLAY="${_NICO_CORE_CMD_DISPLAY}${_NICO_CORE_CMD_DISPLAY:+ }${_quoted_arg}"
    done

    # Warn if nico-core.yaml still contains example placeholder values.
    if [[ -z "${CORE_VALUES}" ]] && \
       grep -q "api-examplesite.example.com\|sitename = \"examplesite\"\|examplesite.example.com" \
            "${SCRIPT_DIR}/values/nico-core.yaml" 2>/dev/null; then
        echo "WARNING: values/nico-core.yaml still contains example placeholder values."
        echo "  Update nico-api.hostname, sitename, initial_domain_name, dhcp_servers,"
        echo "  site_fabric_prefixes, deny_prefixes, pools, and networks for your site."
        echo "  Or use --core-values /path/to/your-site-values.yaml to skip nico-core.yaml."
        echo ""
    fi

    # Warn if the DPU compatibility .forge zone isn't being served. Existing
    # DPU agent binaries are hardcoded to resolve carbide-pxe.forge,
    # carbide-ntp.forge, etc. Either the built-in unbound chart serves them
    # (enabled + localData populated with the .forge hostnames) or external
    # DNS has to. See helm-prereqs/README.md → "DPU compatibility DNS
    # (.forge zone)".
    if [[ -z "${CORE_VALUES}" ]] && \
       ! grep -qE "^[[:space:]]*-[[:space:]]*name:[[:space:]]*[a-z-]+\.forge" \
            "${SCRIPT_DIR}/values/nico-core.yaml" 2>/dev/null; then
        echo "WARNING: no DPU compatibility .forge zone configured in values/nico-core.yaml."
        echo "  DPU agents will fail to resolve carbide-pxe.forge / carbide-ntp.forge /"
        echo "  carbide-api.forge unless your external DNS already serves those names."
        echo "  To use the built-in unbound chart instead, enable unbound and uncomment"
        echo "  the localData example in values/nico-core.yaml (under the unbound block)."
        echo "  See helm-prereqs/README.md → \"DPU compatibility DNS (.forge zone)\"."
        echo ""
    fi

    echo ""
    echo "========================================================================="
    echo "  ACTION REQUIRED: Before deploying NICo Core, confirm you have updated:"
    echo "    ${_CORE_VALUES_FILE}"
    echo ""
    echo "  Key fields:"
    echo "    global.image.repository   — ${NICO_IMAGE_REGISTRY}/${NICO_CORE_IMAGE_NAME}"
    echo "    global.image.tag          — ${NICO_CORE_IMAGE_TAG}"
    echo "    nico-api.hostname      — your site hostname"
    echo "    nico-api.siteConfig    — site-specific network/pool/IB config"
    echo "========================================================================="
    echo ""
    if "${AUTO_YES}"; then
        _reply="Y"
    else
        read -r -p "  ➤  Deploy NICo Core now? [Y/n] " _reply
        echo ""
    fi
    if [[ "${_reply:-Y}" =~ ^[Yy]$ ]]; then
        # Create the client TLS Secret for the opt-in KMIP KEK provider once
        # the operator has accepted the deployment, so a declined run leaves
        # the Secret a running nico-api mounts untouched. nico-api mounts it
        # through extraVolumes and validates the provider at startup, so it
        # must exist before the Core helm install below.
        if [[ -n "${NICO_KMIP_CLIENT_DIR:-}" ]]; then
            _create_kmip_client_secret "${NICO_KMIP_CLIENT_DIR}"
        fi
        if "${INSTALL_DPF}"; then
            # Do not inspect or persist the bootstrap credential until the
            # operator has accepted the Core deployment. A declined DPF run
            # leaves any existing Secret and ownership mode alone.
            _CONFIGURED_CREDENTIAL_FILE_SECRET="$(_nico_api_credential_file_secret_name \
                "${_CORE_VALUES_FILE}")"
            _prepare_bmc_v0_bootstrap_secret "${_CONFIGURED_CREDENTIAL_FILE_SECRET}"
            if "${_BMC_V0_BOOTSTRAP_ENABLED}"; then
                _append_bmc_v0_core_values
            fi
        fi
        _SETUP_PHASE="[6/6] NICo Core"
        echo "=== [6/6] NICo Core ==="
        _prepare_core_legacy_alias_namespaces
        # The nico-api chart hashes its ConfigMap inputs into the pod
        # template. A rerun with an unchanged image but changed site config
        # therefore performs the required rollout within this single Helm
        # upgrade; an unchanged rerun does not restart Core.
        (cd "${SCRIPT_DIR}/.." && "${NICO_CORE_CMD[@]}")

        if "${INSTALL_DPF}"; then
            echo "DPF is enabled. DPU provisioning waits until the site-wide BMC root"
            echo "is available from the watched credential file or persistent backend."
            echo "See docs/manuals/dpf.md §3.6 for the supported credential workflows."
        fi
        _CORE_INSTALLED_THIS_RUN=true
    else
        # Core deploys from a rendered mktemp values file that the EXIT
        # trap deletes, so point back at setup.sh rather than print a command
        # whose values path will no longer exist.
        echo "Skipped. Re-run setup.sh with the same options to deploy NICo Core."
    fi
fi

# ---------------------------------------------------------------------------
# Site kustomize overlay — applies site-specific resources that are not
# managed by the NICo Helm chart (e.g. per-pod LoadBalancer Services,
# additional StatefulSets, or supplemental MetalLB config). Idempotent.
# ---------------------------------------------------------------------------
if [[ -n "${SITE_OVERLAY}" ]]; then
    _SETUP_PHASE="site overlay"
    echo "=== Site overlay: $(basename "${SITE_OVERLAY}") ==="
    kubectl apply -k "${SITE_OVERLAY}"
    echo "Site overlay applied"
fi

# ---------------------------------------------------------------------------
# Observability (optional) — local Loki + Tempo + OTEL collector +
# kube-prometheus-stack. Runs BEFORE the REST section so infra-only /
# --skip-rest installs still get monitoring. Self-contained and idempotent;
# can also be run standalone at any later time:
#   helm-prereqs/observability/install-observability.sh
# Docs: helm-prereqs/observability/README.md
# ---------------------------------------------------------------------------
_resolve_nico_servicemonitors_mode() {
    local core_installed_this_run="$1"
    local requested_mode="${NICO_SERVICEMONITORS:-}"

    if [[ "${core_installed_this_run}" == "true" ]]; then
        printf '%s\n' "${requested_mode:-true}"
    elif [[ "${requested_mode}" == "false" ]]; then
        printf 'false\n'
    else
        # Never upgrade an existing Core release from this checkout unless the
        # same setup run successfully installed it. This also covers a declined
        # Core prompt in addition to --skip-core.
        printf 'hint\n'
    fi
}

_OBSERVABILITY_INSTALLED=false
if "${WITH_OBSERVABILITY}"; then
    echo ""
    _SETUP_PHASE="observability"
    echo "=== Observability (--with-observability) ==="
    # The stack is optional: a failure here must not abort the rest of the install.
    # Reconcile Core metrics only when this run installed Core from the same tree.
    # Otherwise use the standalone-safe hint path and leave any existing release untouched.
    _nico_servicemonitors_mode="$(_resolve_nico_servicemonitors_mode \
        "${_CORE_INSTALLED_THIS_RUN}")"
    if NICO_SERVICEMONITORS="${_nico_servicemonitors_mode}" \
        "${SCRIPT_DIR}/observability/install-observability.sh"; then
        _OBSERVABILITY_INSTALLED=true
    else
        echo "WARNING: observability install failed (optional component) — continuing."
        echo "         Re-run it any time: ${SCRIPT_DIR}/observability/install-observability.sh"
    fi
else
    echo ""
    echo "=== Observability — skipped (pass --with-observability or run observability/install-observability.sh later) ==="
fi

# The initial guard proved that both the desired Deployment and active Flow
# Pods are manager-free. After preflight and the Core phase completes or is
# skipped, revoke predecessor hook credentials and RBAC before --skip-rest can
# exit. Fresh installs have no legacy markers, so this is a read-only no-op.
"${SCRIPT_DIR}/cleanup-legacy-flow-managers.sh"

# ---------------------------------------------------------------------------
# 7. NICo REST full stack
#    Order of operations:
#      7a. Resolve NICo REST repo + CA signing secret
#      7b. NICo REST CA issuer ClusterIssuer (cert-manager.io)
#      7c. NICo REST postgres (deprecated standalone StatefulSet, only while
#          Temporal or Keycloak still uses it)
#      7d. Keycloak (dev IdP)
#      7e. Temporal namespace + TLS certs (issued by the NICo REST CA issuer)
#      7f. Temporal helm chart
#      7g. NICo REST helm chart (API, cert-manager, workflow, site-manager)
#      7h. NICo Flow
#      7i. NICo REST site-agent
# ---------------------------------------------------------------------------
echo ""
_SETUP_PHASE="[7/7] NICo REST"
echo "=== [7/7] NICo REST ==="

if "${SKIP_REST}"; then
    echo "Skipped (--skip-rest flag set)."
    # Vault resources retained in phase 5 come out once nothing references Vault.
    _release_retained_vault_resources
    echo ""
    echo "=== Setup complete (NICo REST skipped) ==="
    _SETUP_PHASE="complete"
    exit 0
fi

# --- 7a. NICo REST source tree and Helm charts (in-tree) -------------------------
# preflight.sh resolves and validates rest-api/ into NICO_REST_DIR and
# helm/rest/ into NICO_REST_HELM_DIR.
# If it didn't, preflight already errored out — guard the consumer side too in
# case someone sources setup.sh without going through preflight.
if [[ -z "${NICO_REST_DIR:-}" ]]; then
    echo "ERROR: NICO_REST_DIR is unset — preflight didn't resolve rest-api/. Make sure your checkout contains rest-api/."
    exit 1
fi
if [[ -z "${NICO_REST_HELM_DIR:-}" ]]; then
    echo "ERROR: NICO_REST_HELM_DIR is unset — preflight didn't resolve helm/rest/. Make sure your checkout contains helm/rest/nico-rest and helm/rest/nico-rest-site-agent."
    exit 1
fi
if [[ -z "${_TEMPORAL_USE_HA_POSTGRES:-}" || -z "${_KEYCLOAK_USE_HA_POSTGRES:-}" ]]; then
    echo "ERROR: preflight couldn't resolve temporal.useHaPostgres and keycloak.useHaPostgres. Fix the preflight errors about them and re-run setup.sh." >&2
    exit 1
fi
echo "NICo REST source: ${NICO_REST_DIR}"
echo "NICo REST charts: ${NICO_REST_HELM_DIR}"

# Create NICo REST namespace
kubectl create namespace nico-rest 2>/dev/null || true

# CA signing secret — needed by the NICo REST cert-manager component (internal PKI)
# and the cert-manager.io ClusterIssuer. gen-site-ca.sh creates it in
# both the NICo REST and cert-manager namespaces in one shot.
if kubectl get secret ca-signing-secret -n nico-rest &>/dev/null; then
    echo "ca-signing-secret already present — skipping CA generation"
else
    echo "Generating NICo REST CA signing secret..."
    (cd "${NICO_REST_DIR}" && ./scripts/gen-site-ca.sh)
fi

# --- 7b. ClusterIssuer -------------------------------------------------------
_SETUP_PHASE="[7b/7] NICo REST CA issuer ClusterIssuer"
echo "=== [7b/7] NICo REST CA issuer ClusterIssuer ==="
(cd "${NICO_REST_DIR}" && kubectl apply -k deploy/kustomize/base/cert-manager-io)

# --- 7c. NICo REST postgres --------------------------------------------------------
# Deprecated standalone postgres StatefulSet with pre-initialised databases:
# nico (orphaned, no live component targets it), temporal, temporal_visibility,
# keycloak. Applied only while temporal.useHaPostgres or keycloak.useHaPostgres
# resolves to false (preflight section 8), so a new Site never gets it. See
# "Consolidating Temporal/Keycloak onto nico-pg-cluster" in README.md.
#
# Kubernetes rejects updates to a StatefulSet's volumeClaimTemplates (2.2 raised
# the data request from 1Gi to 10Gi). When the server dry-run reports that
# rejection, delete the StatefulSet with --cascade=orphan so the pod and PVC
# survive, then let the regular apply recreate it and adopt the pod. The PVC of
# an upgraded site keeps its original size; see docs/manuals/upgrade.md.
_recreate_rest_postgres_statefulset() {
    local dry_run_output
    if dry_run_output="$(kubectl apply -k deploy/kustomize/base/postgres --dry-run=server 2>&1)"; then
        return 0
    fi
    if ! grep -q 'updates to statefulset spec for fields other than' <<< "${dry_run_output}"; then
        return 0
    fi
    echo "postgres StatefulSet has immutable spec changes; recreating it with --cascade=orphan (pod and PVC are kept)"
    kubectl delete statefulset postgres -n postgres --cascade=orphan
}
_SETUP_PHASE="[7c/7] NICo REST postgres"
if [[ "${_TEMPORAL_USE_HA_POSTGRES}" == "true" && "${_KEYCLOAK_USE_HA_POSTGRES}" == "true" ]]; then
    echo "=== [7c/7] NICo REST postgres skipped (Temporal and Keycloak use nico-pg-cluster) ==="
else
    echo "=== [7c/7] NICo REST postgres (deprecated standalone StatefulSet) ==="
    (cd "${NICO_REST_DIR}" && _recreate_rest_postgres_statefulset)
    (cd "${NICO_REST_DIR}" && kubectl apply -k deploy/kustomize/base/postgres)
    kubectl rollout status statefulset/postgres -n postgres --timeout=180s
    echo "NICo REST postgres ready"
fi

# Records where a workload's database lives, so preflight can still tell after
# the workload is deleted. Every deploy also clears the migration receipt: the
# workload now runs on nico-pg-cluster, or the copy is stale.
_record_db_location() {
    local _component="$1" _location=standalone
    [[ "$2" != "true" ]] || _location=nico-pg-cluster
    kubectl get configmap "${_DB_RECORD_CONFIGMAP}" -n postgres >/dev/null 2>&1 \
        || kubectl create configmap "${_DB_RECORD_CONFIGMAP}" -n postgres >/dev/null
    kubectl patch configmap "${_DB_RECORD_CONFIGMAP}" -n postgres --type merge \
        -p "{\"data\":{\"${_component}\":\"${_location}\",\"${_component}-migrated\":null}}" >/dev/null
}

# Preflight checked each move against the migration receipt when setup.sh
# started, but phases 1 to 6 ran since. Checking again right before the
# workload is repointed stops setup if it was restarted in the meantime,
# instead of moving it onto a stale copy.
_recheck_db_cutover() {
    _can_move_db "$1" || return 0
    BLOCKING_ERRORS=()
    _check_db_cutover "$1" "$2"
    if [[ ${#BLOCKING_ERRORS[@]} -gt 0 ]]; then
        printf 'ERROR: %s\n' "${BLOCKING_ERRORS[@]}" >&2
        echo "  setup.sh stopped before repointing $1." >&2
        exit 1
    fi
}

# --- 7d. Keycloak (conditional) -----------------------------------------------
# Only deploy Keycloak if nico-rest.yaml has keycloak.enabled: true.
# If using external OAuth2/OIDC (Option B in nico-rest.yaml), skip this step.
# Dev OIDC IdP, pre-loaded with the configured NICo development realm + test users.
# nico-rest-api talks to it at http://keycloak.nico-rest:8082
_SETUP_PHASE="[7d/7] Keycloak"
_KC_ENABLED="$(_yaml_toplevel_value "${SCRIPT_DIR}/values/nico-rest.yaml" keycloak enabled)"
[[ "${_KC_ENABLED}" == "true" ]] || _KC_ENABLED="false"

if [[ "${_KC_ENABLED}" == "true" ]]; then
    echo "=== [7d/7] Keycloak ==="

    # keycloak.useHaPostgres, as resolved by preflight section 8, picks the
    # database. It is distinct from nico-rest.yaml's keycloak.enabled (deployed
    # at all) above.
    # keycloak.namespace — must match what eso-external-secrets.yaml's
    # nico-keycloak-db-eso targets, so KEYCLOAK_NS (read by keycloak/setup.sh)
    # agrees with it. An operator-supplied KEYCLOAK_NS env var still wins, same
    # as every other script in this feature (keycloak/setup.sh, clean.sh,
    # migrate-temporal-keycloak-db.sh) — don't clobber it with the values.yaml
    # default. On nico-pg-cluster, preflight requires the two to match.
    if [[ -z "${KEYCLOAK_NS:-}" ]]; then
        export KEYCLOAK_NS="$(_yaml_toplevel_value "${SCRIPT_DIR}/values.yaml" keycloak namespace)"
        export KEYCLOAK_NS="${KEYCLOAK_NS:-nico-rest}"
    fi

    if [[ "${_KEYCLOAK_USE_HA_POSTGRES}" == "true" ]]; then
        # ESO only syncs into a namespace that exists. Phase 7a creates just
        # nico-rest, and keycloak/setup.sh creates any other one after this wait.
        kubectl create namespace "${KEYCLOAK_NS}" 2>/dev/null || true
        echo "Waiting for Keycloak DB credentials to be synced by ESO (nico-keycloak-pg-creds in ${KEYCLOAK_NS})..."
        for _kc_i in $(seq 1 24); do
            if kubectl get secret nico-keycloak-pg-creds -n "${KEYCLOAK_NS}" &>/dev/null; then
                break
            fi
            if [[ "${_kc_i}" -eq 24 ]]; then
                echo "ERROR: nico-keycloak-pg-creds not synced after 120s." >&2
                echo "  Check: kubectl describe clusterexternalsecret nico-keycloak-db-eso" >&2
                echo "  Ensure phase 5 synced nico-prereqs with keycloak.useHaPostgres set to auto or true." >&2
                echo "  With postgresql.enabled: false, create it yourself, as \"Using an external or out-of-band PostgreSQL\" in helm-prereqs/README.md describes." >&2
                exit 1
            fi
            echo "  nico-keycloak-pg-creds not yet synced (${_kc_i}/24) — retrying in 5s..."
            sleep 5
        done
        echo "Keycloak DB credentials ready — targeting nico-pg-cluster"
        # Reference the ESO-synced Secret directly (secretKeyRef in
        # deployment.yaml) rather than reading the password into this shell —
        # it never needs to touch a plaintext env value or process argument.
        export KEYCLOAK_DB_HOST="nico-pg-cluster.postgres.svc.cluster.local"
        export KEYCLOAK_DB_NAME="keycloak"
        export KEYCLOAK_DB_USER="keycloak.nico"
        # nico-pg-cluster's pg_hba.conf requires TLS (see the tls.enabled note
        # on the Temporal override below) — "require" encrypts the connection.
        # It does not verify the server certificate/hostname; that needs a
        # truststore wired to the operator's CA, not done here.
        export KEYCLOAK_DB_SSLMODE="require"
        export KEYCLOAK_DB_PASSWORD_SECRET_NAME="nico-keycloak-pg-creds"
        export KEYCLOAK_DB_PASSWORD_SECRET_KEY="password"
    else
        # keycloak/setup.sh keeps any KEYCLOAK_DB_* it inherits, so clear them
        # to make it use its standalone defaults.
        unset KEYCLOAK_DB_HOST KEYCLOAK_DB_NAME KEYCLOAK_DB_USER KEYCLOAK_DB_SSLMODE \
            KEYCLOAK_DB_PASSWORD_SECRET_NAME KEYCLOAK_DB_PASSWORD_SECRET_KEY
    fi

    # The realm and the client for the client scope step in keycloak/setup.sh.
    _set_keycloak_scope_target "${SCRIPT_DIR}/values/nico-rest.yaml"

    _recheck_db_cutover keycloak "${_KEYCLOAK_USE_HA_POSTGRES}"
    "${SCRIPT_DIR}/keycloak/setup.sh"
    _record_db_location keycloak "${_KEYCLOAK_USE_HA_POSTGRES}"
    echo "Keycloak ready"
else
    echo "=== [7d/7] Keycloak — skipped (keycloak.enabled is not true in nico-rest.yaml) ==="
fi

# --- 7e. Temporal namespace + TLS certs + db-creds --------------------------
_SETUP_PHASE="[7e/7] Temporal TLS bootstrap"
echo "=== [7e/7] Temporal TLS bootstrap ==="
(cd "${NICO_REST_DIR}" && kubectl apply -f deploy/kustomize/base/temporal-helm/namespace.yaml)
(cd "${NICO_REST_DIR}" && kubectl apply -f deploy/kustomize/base/temporal-helm/db-creds.yaml)
(cd "${NICO_REST_DIR}" && kubectl apply -f deploy/kustomize/base/temporal-helm/certificates.yaml)

echo "Waiting for temporal TLS certificates to be issued..."
kubectl wait --for=condition=Ready certificate/server-interservice-cert \
    -n temporal --timeout=120s
kubectl wait --for=condition=Ready certificate/server-cloud-cert \
    -n temporal --timeout=120s
kubectl wait --for=condition=Ready certificate/server-site-cert \
    -n temporal --timeout=120s
echo "Temporal TLS certs ready"

# --- 7f. Temporal ------------------------------------------------------------
# temporal.useHaPostgres, as resolved by preflight section 8, picks the
# database. See README's "Consolidating Temporal/Keycloak onto nico-pg-cluster"
# and helm-prereqs/scripts/migrate-temporal-keycloak-db.sh for moving existing
# workflow history over.
_SETUP_PHASE="[7f/7] Temporal"
echo "=== [7f/7] Temporal ==="

TEMPORAL_CMD=(
    helm upgrade --install temporal "${NICO_REST_DIR}/temporal-helm/temporal"
    --namespace temporal
    -f "${NICO_REST_DIR}/temporal-helm/temporal/values-kind.yaml"
    --timeout 300s --wait
)

if [[ "${_TEMPORAL_USE_HA_POSTGRES}" == "true" ]]; then
    echo "Waiting for Temporal DB credentials to be synced by ESO (nico-temporal-pg-creds in temporal)..."
    for _tp_i in $(seq 1 24); do
        if kubectl get secret nico-temporal-pg-creds -n temporal &>/dev/null; then
            break
        fi
        if [[ "${_tp_i}" -eq 24 ]]; then
            echo "ERROR: nico-temporal-pg-creds not synced after 120s." >&2
            echo "  Check: kubectl describe clusterexternalsecret nico-temporal-db-eso" >&2
            echo "  Ensure phase 5 synced nico-prereqs with temporal.useHaPostgres set to auto or true." >&2
            echo "  With postgresql.enabled: false, create it yourself, as \"Using an external or out-of-band PostgreSQL\" in helm-prereqs/README.md describes." >&2
            exit 1
        fi
        echo "  nico-temporal-pg-creds not yet synced (${_tp_i}/24) — retrying in 5s..."
        sleep 5
    done
    echo "Temporal DB credentials ready — targeting nico-pg-cluster"

    # Mirror the nico-rest-workflow worker fix (#3284): override the chart's
    # postgres.postgres defaults at install time rather than editing
    # values-kind.yaml in place, so the legacy target keeps working unchanged
    # for Sites still on it. nico-temporal-pg-creds (synced by ESO
    # above) already carries a "password" key, matching the chart's
    # persistence.secretKey default — no need to copy it into another Secret.
    #
    # tls.enabled: true is required — nico-pg-cluster's pg_hba.conf only
    # accepts encrypted connections (Zalando operator default), and any
    # unrecognized key under persistence.default/visibility.sql passes
    # straight through into the rendered SQL persistence config
    # (server-configmap.yaml), so this is the supported way to turn it on.
    # Without it, temporal-schema-update crash-loops on every attempt with
    # "pg_hba.conf rejects connection ... no encryption" (verified on dev6).
    _TEMPORAL_CREDS_FILE="$(mktemp)"
    cat > "${_TEMPORAL_CREDS_FILE}" <<EOF
server:
  config:
    persistence:
      secretName: "nico-temporal-pg-creds"
      default:
        sql:
          host: "nico-pg-cluster.postgres.svc.cluster.local"
          database: "temporal"
          user: "temporal.nico"
          existingSecret: "nico-temporal-pg-creds"
          tls:
            enabled: true
      visibility:
        sql:
          host: "nico-pg-cluster.postgres.svc.cluster.local"
          database: "temporal_visibility"
          user: "temporal.nico"
          existingSecret: "nico-temporal-pg-creds"
          tls:
            enabled: true
EOF
    TEMPORAL_CMD+=(-f "${_TEMPORAL_CREDS_FILE}")
fi

_recheck_db_cutover temporal "${_TEMPORAL_USE_HA_POSTGRES}"
"${TEMPORAL_CMD[@]}"
_record_db_location temporal "${_TEMPORAL_USE_HA_POSTGRES}"
echo "Temporal ready"

# Create the Temporal namespaces required by NICo REST workers (requires mTLS)
echo "Creating Temporal cloud and site namespaces..."
_TEMPORAL_ADDR="temporal-frontend.temporal:7233"
_TEMPORAL_TLS="--tls-cert-path /var/secrets/temporal/certs/server-interservice/tls.crt \
    --tls-key-path /var/secrets/temporal/certs/server-interservice/tls.key \
    --tls-ca-path /var/secrets/temporal/certs/server-interservice/ca.crt \
    --tls-server-name interservice.server.temporal.local"
_wait_for_temporal() {
    local _output=""

    echo "Waiting for Temporal frontend and admin tools..."
    kubectl rollout status deploy/temporal-frontend -n temporal --timeout=120s
    kubectl rollout status deploy/temporal-admintools -n temporal --timeout=120s

    for _i in $(seq 1 24); do
        if _output="$(kubectl exec -n temporal deploy/temporal-admintools -- \
            sh -c "temporal operator namespace list --address ${_TEMPORAL_ADDR} ${_TEMPORAL_TLS}" 2>&1)"; then
            echo "Temporal frontend ready"
            return
        fi
        echo "  Waiting for Temporal API (${_i}/24)..."
        sleep 5
    done

    echo "ERROR: Temporal frontend is not ready for namespace operations" >&2
    echo "${_output}" >&2
    exit 1
}

_create_temporal_namespace() {
    local _namespace="$1"
    local _output

    # Idempotency fast-path: skip creation when the namespace already exists.
    # Any describe failure (not-found or transient) falls through to create,
    # which propagates genuine errors with diagnostics below.
    if kubectl exec -n temporal deploy/temporal-admintools -- \
        sh -c "temporal operator namespace describe -n \"\$1\" --address ${_TEMPORAL_ADDR} ${_TEMPORAL_TLS}" \
        sh "${_namespace}" >/dev/null 2>&1; then
        echo "Temporal namespace ${_namespace} already exists"
        return
    fi

    if _output="$(kubectl exec -n temporal deploy/temporal-admintools -- \
        sh -c "temporal operator namespace create -n \"\$1\" --retention 72h --address ${_TEMPORAL_ADDR} ${_TEMPORAL_TLS}" \
        sh "${_namespace}" 2>&1)"; then
        echo "Temporal namespace ${_namespace} ready"
        return
    fi

    if printf "%s" "${_output}" | grep -qi "already exists"; then
        echo "Temporal namespace ${_namespace} already exists"
        return
    fi

    echo "ERROR: failed to create Temporal namespace ${_namespace}" >&2
    echo "${_output}" >&2
    exit 1
}

_verify_temporal_namespaces() {
    local _output
    local _missing=()
    local _namespace

    if ! _output="$(kubectl exec -n temporal deploy/temporal-admintools -- \
        sh -c "temporal operator namespace list --address ${_TEMPORAL_ADDR} ${_TEMPORAL_TLS}" 2>&1)"; then
        echo "ERROR: failed to list Temporal namespaces" >&2
        echo "${_output}" >&2
        exit 1
    fi

    for _namespace in "$@"; do
        if ! printf "%s" "${_output}" | grep -Eq "(^|[^[:alnum:]_-])${_namespace}([^[:alnum:]_-]|$)"; then
            _missing+=("${_namespace}")
        fi
    done

    if [[ ${#_missing[@]} -gt 0 ]]; then
        echo "ERROR: missing Temporal namespace(s): ${_missing[*]}" >&2
        echo "${_output}" >&2
        exit 1
    fi

    echo "Verified Temporal namespaces: $*"
}

_wait_for_temporal
_create_temporal_namespace cloud
_create_temporal_namespace site
# flow Temporal namespace — required by NICo Flow workers; pod panics on startup if absent.
_create_temporal_namespace flow
_verify_temporal_namespaces cloud site flow
echo "Temporal namespaces ready"

_SETUP_PHASE="[7g/7] NICo REST helm chart"
# --- 7g. NICo REST helm chart -------------------------------------------------
# Wait for ESO to sync the Zalando-generated REST DB credentials into nico-rest.
# nico-rest-db-eso ClusterExternalSecret creates nico-rest-pg-creds once the
# nico-rest namespace (created in 7a) is visible to ESO. The nico-rest-db
# pre-install hook will fail immediately if the secret is missing.
echo "Waiting for REST DB credentials to be synced by ESO (nico-rest-pg-creds in nico-rest)..."
for _rdc_i in $(seq 1 24); do
    if kubectl get secret nico-rest-pg-creds -n nico-rest &>/dev/null; then
        break
    fi
    if [[ "${_rdc_i}" -eq 24 ]]; then
        echo "ERROR: nico-rest-pg-creds not synced after 120s." >&2
        echo "  Check: kubectl describe clusterexternalsecret nico-rest-db-eso" >&2
        echo "  Ensure the nico-rest namespace exists and rest.enabled=true in nico-prereqs." >&2
        exit 1
    fi
    echo "  nico-rest-pg-creds not yet synced (${_rdc_i}/24) — retrying in 5s..."
    sleep 5
done
echo "REST DB credentials ready"

# Write credentials to a temp file rather than --set so they are not visible
# in process arguments and are not subject to Helm's --set special-char escaping.
_NICO_REST_CREDS_FILE="$(mktemp)"
chmod 600 "${_NICO_REST_CREDS_FILE}"
printf 'nico-rest-common:\n  secrets:\n    dbCreds:\n      username: "%s"\n      password: "%s"\n' \
    "$(kubectl get secret nico-rest-pg-creds -n nico-rest -o jsonpath='{.data.username}' | base64 -d)" \
    "$(kubectl get secret nico-rest-pg-creds -n nico-rest -o jsonpath='{.data.password}' | base64 -d)" \
    > "${_NICO_REST_CREDS_FILE}"
# The workflow workers missed the nico-pg-cluster consolidation (#3081): the
# subchart defaults still point at the legacy postgres.postgres/nico database
# (zero tables), so every DB activity fails with SQLSTATE 42P01 (relation
# "site" does not exist) and no site can ever leave Pending. Align the worker
# DB target with nico-rest-api at install time (password comes from the
# db-creds Secret the nico-rest-common hook creates from the values above).
printf 'nico-rest-workflow:\n  secrets:\n    dbCreds: "db-creds"\n  config:\n    db:\n      host: "nico-pg-cluster.postgres.svc.cluster.local"\n      name: "nico_rest"\n      user: "nico-rest.nico"\n' \
    >> "${_NICO_REST_CREDS_FILE}"

NICO_HELM_CHART="${NICO_REST_HELM_DIR}/nico-rest"
NICO_REST_CMD=(
    helm upgrade --install nico-rest "${NICO_HELM_CHART}"
    --namespace nico-rest
    -f "${SCRIPT_DIR}/values/nico-rest.yaml"
    -f "${_NICO_REST_CREDS_FILE}"
    --set global.image.repository="${NICO_IMAGE_REGISTRY}"
    --set global.image.tag="${NICO_REST_IMAGE_TAG}"
    --timeout 600s --wait
)

if [[ -n "${REGISTRY_PULL_SECRET:-}" ]]; then
    # Build dockerconfigjson for the image-pull-secret that the NICo REST common
    # chart creates. The registry host is derived from NICO_IMAGE_REGISTRY so this
    # works for nvcr.io and private non-NGC registries.
    _nico_registry_server="${NICO_IMAGE_REGISTRY%%/*}"
    _nico_docker_cfg="$(printf '{"auths":{"%s":{"username":"%s","password":"%s"}}}' \
        "${_nico_registry_server}" \
        "${REGISTRY_PULL_USERNAME:-\$oauthtoken}" \
        "${REGISTRY_PULL_SECRET}" | base64 | tr -d '\n')"
    NICO_REST_CMD+=(
        --set "nico-rest-common.secrets.imagePullSecret.dockerconfigjson=${_nico_docker_cfg}"
    )
else
    echo "REGISTRY_PULL_SECRET not set — omitting NICo REST image pull secret override."
    echo "NICo REST images must be public, preloaded, or configured with existing imagePullSecrets in values."
fi

echo ""
echo "========================================================================="
echo "  NICo REST"
echo "    Image:  ${NICO_IMAGE_REGISTRY}  tag: ${NICO_REST_IMAGE_TAG}"
echo "    Values: ${SCRIPT_DIR}/values/nico-rest.yaml"
echo "    Auth:   Keycloak dev instance (step 7d) — update nico-rest.yaml for production IdP"
echo "========================================================================="
echo ""
if "${AUTO_YES}"; then
    _nico_reply="Y"
else
    read -r -p "  ➤  Deploy NICo REST now? [Y/n] " _nico_reply
    echo ""
fi
if [[ "${_nico_reply:-Y}" =~ ^[Yy]$ ]]; then
    "${NICO_REST_CMD[@]}"
    rm -f "${_NICO_REST_CREDS_FILE}"
else
    rm -f "${_NICO_REST_CREDS_FILE}"
    echo "Skipped NICo REST. Re-run with -y or answer Y to deploy."
    # Vault resources retained in phase 5 come out once nothing references Vault.
    _release_retained_vault_resources
    echo ""
    echo "=== Setup complete (NICo REST skipped) ==="
    exit 0
fi

# --- 7h. NICo Flow ------------------------------------------------------------
# Flow is the task, policy, and automation service. It runs in its own `flow`
# namespace and serves gRPC on port 50051.
#
# Runs BEFORE the site-agent (7i) so that flow.flow.svc.cluster.local:50051
# exists when the site-agent starts and attempts its Flow gRPC connection.
#
# Prerequisites already in place by this point:
#   - flow database on nico-pg-cluster (helm-prereqs postgresql.yaml)
#   - flow.nico DB credentials synced into the flow namespace by the
#     flow-db-eso ClusterExternalSecret
#   - Temporal `flow` namespace (created in phase 7f above)
#   - nico-rest-ca-issuer ClusterIssuer (installed by phase 7b — issues the
#     temporal-client-certs)
#   - vault-nico-issuer ClusterIssuer (issues the SPIFFE cert; site-issuer
#     takes its place with --skip-vault)
#
# Same pre-apply-cert dance as the site-agent: render the Certificate(s) ahead
# of the helm install so cert-manager has time to issue them and the pod doesn't
# hit a FailedMount race on the spiffe / temporal-client-certs secrets.
_SETUP_PHASE="[7h/7] NICo Flow"
echo "=== [7h/7] NICo Flow ==="

NICO_FLOW_CHART="${SCRIPT_DIR}/../helm/nico-flow"
NICO_FLOW_NAMESPACE="flow"

NICO_FLOW_ARGS=(
    --namespace "${NICO_FLOW_NAMESPACE}"
    --create-namespace
    --set "global.image.repository=${NICO_IMAGE_REGISTRY}"
    ## Flow ships on the same image release line as NICo REST, so reuse
    ## NICO_REST_IMAGE_TAG rather than NICO_CORE_IMAGE_TAG.
    --set "global.image.tag=${NICO_REST_IMAGE_TAG}"
)
# Without Vault the Flow SPIFFE certificate is signed by site-issuer, the
# same CA ClusterIssuer as the Core certificates (kind and group pinned
# with the name); temporalCert keeps nico-rest-ca-issuer. --set wins over
# the --flow-values file.
if ! "${INSTALL_VAULT}"; then
    NICO_FLOW_ARGS+=(
        --set "global.certificate.issuerRef.name=site-issuer"
        --set "global.certificate.issuerRef.kind=ClusterIssuer"
        --set "global.certificate.issuerRef.group=cert-manager.io"
    )
fi

# Site-specific Flow values. Every run resets the release to the chart
# defaults plus the arguments above, so overrides must live in this file.
if [[ -n "${FLOW_VALUES}" ]]; then
    NICO_FLOW_ARGS+=(-f "${FLOW_VALUES}")
fi

# Render the dockerconfigjson for the chart-managed image-pull-secret. Same
# pattern as the NICo REST common chart - keep the registry credential on
# the helm command line so the chart template can install it as a
# pre-install hook (pod can't pull from nvcr.io otherwise).
if [[ -n "${REGISTRY_PULL_SECRET:-}" ]]; then
    _flow_registry_server="${NICO_IMAGE_REGISTRY%%/*}"
    _flow_docker_cfg="$(printf '{"auths":{"%s":{"username":"%s","password":"%s"}}}' \
        "${_flow_registry_server}" \
        "${REGISTRY_PULL_USERNAME:-\$oauthtoken}" \
        "${REGISTRY_PULL_SECRET}" | base64 | tr -d '\n')"
    NICO_FLOW_ARGS+=(
        --set "global.imagePullSecrets[0].name=image-pull-secret"
        --set "imagePullSecret.dockerconfigjson=${_flow_docker_cfg}"
    )
fi

# Pre-apply the Namespace and Certificates so cert-manager can issue secrets
# before the pod schedules. Certificate names come from the rendered chart so a
# values file that renames them is followed. The namespace cannot move: setup.sh
# and the NICo REST site-agent address flow.flow.svc.cluster.local directly.
# The chart defaults createNamespace=false (helm --create-namespace owns the
# Namespace), but this pre-apply needs the template to render it, so force the
# flag on for the render only.
_flow_render() {
    helm template flow "${NICO_FLOW_CHART}" "${NICO_FLOW_ARGS[@]}" \
        --set createNamespace=true --show-only "templates/$1"
}
_flow_namespace_yaml="$(_flow_render namespace.yaml)"
_flow_certificates_yaml="$(_flow_render certificate.yaml)"
_flow_namespace_rendered="$(printf '%s\n' "${_flow_namespace_yaml}" | kubectl apply --dry-run=client -f - -o name)"
if [[ "${_flow_namespace_rendered}" != "namespace/${NICO_FLOW_NAMESPACE}" ]]; then
    echo "ERROR: the Flow values render namespace '${_flow_namespace_rendered#namespace/}', but setup.sh and the NICo REST site-agent address Flow in namespace '${NICO_FLOW_NAMESPACE}'." >&2
    echo "  Remove namespaceOverride from the --flow-values file." >&2
    exit 1
fi
if ! _flow_certificates_rendered="$(printf '%s\n' "${_flow_certificates_yaml}" | kubectl apply --dry-run=client -f - -o name)"; then
    echo "ERROR: could not read the rendered Flow Certificate names." >&2
    exit 1
fi
if [[ -z "${_flow_certificates_rendered}" ]]; then
    echo "ERROR: the Flow chart rendered no Certificate resources." >&2
    exit 1
fi
mapfile -t _flow_certificates <<< "${_flow_certificates_rendered}"
echo "Pre-applying flow Namespace and Certificates (${_flow_certificates[*]#*/})..."
printf '%s\n' "${_flow_namespace_yaml}" | kubectl apply -f -
printf '%s\n' "${_flow_certificates_yaml}" | kubectl apply -f -
for _flow_cert in "${_flow_certificates[@]}"; do
    kubectl annotate "${_flow_cert}" -n "${NICO_FLOW_NAMESPACE}" \
        "meta.helm.sh/release-name=flow" \
        "meta.helm.sh/release-namespace=${NICO_FLOW_NAMESPACE}" --overwrite
    kubectl label "${_flow_cert}" -n "${NICO_FLOW_NAMESPACE}" \
        "app.kubernetes.io/managed-by=Helm" --overwrite
done

# Annotate/label the namespace itself so the Flow release can adopt the
# namespace created before the main helm install.
kubectl annotate namespace "${NICO_FLOW_NAMESPACE}" \
    "meta.helm.sh/release-name=flow" \
    "meta.helm.sh/release-namespace=${NICO_FLOW_NAMESPACE}" --overwrite
kubectl label namespace "${NICO_FLOW_NAMESPACE}" \
    "app.kubernetes.io/managed-by=Helm" --overwrite

for _flow_cert in "${_flow_certificates[@]}"; do
    echo "Waiting for cert-manager to issue ${_flow_cert#*/}..."
    kubectl wait --for=condition=Ready "${_flow_cert}" \
        -n "${NICO_FLOW_NAMESPACE}" --timeout=120s
done

# Wait for the Flow DB credential ESO sync to land. Fail fast if the Secret
# never appears instead of allowing the helm install to enter an opaque
# FailedMount loop.
_wait_for_secret() {
    local _name="$1"
    local _ns="$2"
    local _hint="$3"
    for _i in $(seq 1 24); do
        if kubectl get secret "${_name}" -n "${_ns}" >/dev/null 2>&1; then
            echo "  ${_name} ready"
            return 0
        fi
        echo "  Waiting for ${_name} (${_i}/24)..."
        sleep 5
    done
    echo "ERROR: Secret ${_name} did not appear in namespace ${_ns} within 120s."
    echo "  ${_hint}"
    return 1
}

# Derive the DB credentials Secret name from the rendered Flow deployment so
# the wait matches whatever the site's Flow values configure (e.g. a Crunchy
# PGO pguser Secret instead of the ESO default). Falls back to the ESO name.
_flow_db_secret="flow.nico.nico-pg-cluster.credentials"
# Stream the render straight into the extractor: never hold the Deployment in
# a shell variable, where --debug shell tracing could log credential-bearing
# extraEnv values.
_flow_db_secret_configured="$(_flow_render deployment.yaml 2>/dev/null \
    | awk '/- name: DB_USER/{found=1; next} found && /^[[:space:]]*name:/ {print $2; exit}' \
    || true)"
[[ -n "${_flow_db_secret_configured}" ]] && _flow_db_secret="${_flow_db_secret_configured}"

echo "Waiting for Flow DB credentials (${_flow_db_secret})..."
_wait_for_secret "${_flow_db_secret}" \
    "${NICO_FLOW_NAMESPACE}" \
    "Synced by the flow-db-eso ClusterExternalSecret in nico-prereqs (default name), or provisioned by the site's Flow values (e.g. a Crunchy PGO pguser Secret when helm-prereqs postgresql.enabled=false). Flow is mandatory: check the database.flow.credentialsSecret in the Flow values and create that Secret in the '${NICO_FLOW_NAMESPACE}' namespace before running setup.sh."

echo "Installing flow helm chart..."
helm upgrade --install flow "${NICO_FLOW_CHART}" \
    "${NICO_FLOW_ARGS[@]}" \
    --timeout 300s --wait
echo "NICo Flow deployed"

# --- 7i. NICo REST site-agent -------------------------------------------------
# The site-agent is a separate chart from the main NICo REST umbrella.
#
# Runs AFTER NICo Flow (7h) so that flow.flow.svc.cluster.local:50051 is
# reachable when the site-agent starts its Flow gRPC connection.
#
# Bootstrap order:
#   1. Create the per-site Temporal namespace BEFORE helm install so the
#      site-agent never starts without it (starting without it causes an
#      immediate nil-pointer panic in RegisterCron).
#   2. Install the chart with bootstrap.enabled=true — a pre-install Helm hook
#      Job (alpine/k8s) runs entirely inside the cluster:
#        a. Calls POST nico-rest-site-manager:8100/v1/site to register the site.
#        b. Waits for the Site CR OTP (populated by site-manager operator).
#        c. Creates site-registration secret with real UUID + OTP.
#      The StatefulSet pod is only created AFTER the hook completes, so there is
#      no FailedMount window. Do NOT pre-create the secret — that would trigger
#      the Job's idempotency check and skip the real bootstrap.
#
# All of this is wired via --set flags so nico-rest.yaml stays registry-agnostic.
NICO_SITE_AGENT_CHART="${NICO_REST_HELM_DIR}/nico-rest-site-agent"

# ---------------------------------------------------------------------------
# Resolve the site UUID — the site-agent must only ever be bound to a UUID
# that a site record in the REST database backs, or its inventory is dropped
# and `nicocli site list` stays empty (the CR+OTP that the bootstrap Job
# creates via POST /v1/site is necessary but NOT sufficient).
# Resolution order:
#   1. explicit NICO_SITE_UUID           — bind to a pre-existing site
#   2. CLUSTER_ID of a prior install     — stable across reruns
#   3. existing REST site row by name    — adopt (idempotent reprovision)
#   4. mint a new UUID                   — the seed below creates its site row
# Then seed the REST DB directly (same record shape as forged's per-env
# envs/*/carbide-rest/site.sql: a 'default' infrastructure_provider for the
# org plus a Pending site row). DB row first, CR second — the bootstrap Job's
# existing POST /v1/site then creates the Site CR + OTP for the same UUID.
# IdP-agnostic: no API token needed.
# ---------------------------------------------------------------------------
NICO_ORG="${NICO_ORG:-ncx}"
# siteName may be bare, single- or double-quoted in YAML; strip either style.
NICO_SITE_NAME="${NICO_SITE_NAME:-$(awk '/^siteName:/{v=$2; gsub(/["'"'"']/,"",v); print v}' "${SCRIPT_DIR}/values.yaml" 2>/dev/null || true)}"
if [[ -z "${NICO_SITE_NAME}" ]]; then
    echo "ERROR: could not resolve the site name (set NICO_SITE_NAME or siteName in values.yaml)" >&2
    exit 1
fi
# These values are interpolated into SQL inside a double-quoted shell string —
# restrict them to a safe charset instead of attempting to escape.
if ! [[ "${NICO_SITE_NAME}" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ && "${NICO_ORG}" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]]; then
    echo "ERROR: NICO_SITE_NAME/NICO_ORG must match [A-Za-z0-9][A-Za-z0-9._-]* (got '${NICO_SITE_NAME}' / '${NICO_ORG}')" >&2
    exit 1
fi

# || true: under set -euo pipefail a kubectl failure here would kill the
# script before the emptiness check that makes seeding optional.
_REST_PG_PRIMARY="$(kubectl get pods -n postgres -l application=spilo \
    -o jsonpath='{range .items[*]}{.metadata.name} {.metadata.labels.spilo-role}{"\n"}{end}' \
    2>/dev/null | awk '$2=="master"{print $1}' | head -1 || true)"
_rest_sql() {   # runs SQL against the nico_rest DB on the Patroni primary
    kubectl exec -n postgres "${_REST_PG_PRIMARY}" -- \
        su postgres -c "psql -d nico_rest -v ON_ERROR_STOP=1 -tAc \"$1\"" 2>/dev/null
}

# CLUSTER_ID reaches the agent via envFrom -> the nico-rest-site-agent-config
# ConfigMap; it never appears as an inline env entry in the StatefulSet spec,
# so it must be read from the ConfigMap. Fetched once; reused by the
# stale-secret guard below.
_PRIOR_CLUSTER_ID="$(kubectl get configmap nico-rest-site-agent-config -n nico-rest \
    -o jsonpath='{.data.CLUSTER_ID}' 2>/dev/null || true)"

if [[ -z "${NICO_SITE_UUID:-}" ]]; then
    # 2. prior install's CLUSTER_ID (stable reruns)
    NICO_SITE_UUID="${_PRIOR_CLUSTER_ID}"
fi
if [[ -z "${NICO_SITE_UUID:-}" && -n "${_REST_PG_PRIMARY}" ]]; then
    # 3. adopt an existing site row with our name
    NICO_SITE_UUID="$(_rest_sql "SELECT id FROM site WHERE name='${NICO_SITE_NAME}' AND org='${NICO_ORG}' AND deleted IS NULL LIMIT 1;" || true)"
    [[ -n "${NICO_SITE_UUID}" ]] && echo "Adopting existing REST site '${NICO_SITE_NAME}' (${NICO_SITE_UUID})"
fi
if [[ -z "${NICO_SITE_UUID:-}" ]]; then
    # 4. mint — the seed below registers it
    if ! command -v python3 &>/dev/null; then
        echo "ERROR: NICO_SITE_UUID is unset and python3 is not available" >&2
        exit 1
    fi
    NICO_SITE_UUID="$(python3 -c 'import uuid; print(uuid.uuid4())')"
fi
# Validate before interpolating into SQL / --set (path 1 accepts arbitrary env).
if ! [[ "${NICO_SITE_UUID}" =~ ^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$ ]]; then
    echo "ERROR: resolved NICO_SITE_UUID is not a valid UUID: '${NICO_SITE_UUID}'" >&2
    exit 1
fi

# Seed the site record (idempotent): provider row per org, site row keyed by
# our UUID. Waits briefly for the REST migrations to have created the tables.
if [[ -n "${_REST_PG_PRIMARY}" ]]; then
    for _s_i in $(seq 1 24); do
        _rest_sql "SELECT 1 FROM site LIMIT 1;" >/dev/null 2>&1 && break
        [[ "${_s_i}" -eq 24 ]] && { echo "ERROR: REST 'site' table not present after 120s — did the nico-rest-db migrations run?" >&2; exit 1; }
        echo "  waiting for REST DB migrations (site table) (${_s_i}/24)..."
        sleep 5
    done
    _rest_sql "INSERT INTO infrastructure_provider (id, name, display_name, org, created, updated, created_by)
        SELECT gen_random_uuid(), 'default', 'default', '${NICO_ORG}', now(), now(), '${NICO_SITE_UUID}'
        WHERE NOT EXISTS (SELECT 1 FROM infrastructure_provider WHERE org='${NICO_ORG}' AND name='default' AND deleted IS NULL);" >/dev/null \
        || { echo "ERROR: failed to seed infrastructure_provider" >&2; exit 1; }
    _rest_sql "INSERT INTO site (id, name, display_name, org, infrastructure_provider_id, registration_token,
            registration_token_expiration, is_infinity_enabled, is_serial_console_enabled, status, created, updated, created_by, config)
        SELECT '${NICO_SITE_UUID}', '${NICO_SITE_NAME}', '${NICO_SITE_NAME}', '${NICO_ORG}',
            (SELECT id FROM infrastructure_provider WHERE org='${NICO_ORG}' AND name='default' AND deleted IS NULL LIMIT 1),
            gen_random_uuid(), now() + interval '7 days', false, false, 'Pending', now(), now(), '${NICO_SITE_UUID}',
            '{\\\"native_networking\\\": true, \\\"network_security_group\\\": true, \\\"flow\\\": true}'
        WHERE NOT EXISTS (SELECT 1 FROM site WHERE id='${NICO_SITE_UUID}');" >/dev/null \
        || { echo "ERROR: failed to seed the site record" >&2; exit 1; }
    # Parity with the REST create handler: it defaults native_networking and
    # network_security_group to true ("v2 networking posture", site.go) and
    # writes a status_detail row in the same transaction; endpoints surfacing
    # status details would otherwise return an empty array for a seeded site.
    _rest_sql "INSERT INTO status_detail (id, entity_id, status, message, count, created, updated)
        SELECT gen_random_uuid(), '${NICO_SITE_UUID}', 'Pending', 'received site creation request, pending pairing', 1, now(), now()
        WHERE NOT EXISTS (SELECT 1 FROM status_detail WHERE entity_id='${NICO_SITE_UUID}');" >/dev/null \
        || echo "WARNING: could not seed the site status_detail row (non-fatal)" >&2
    echo "REST site record ready: '${NICO_SITE_NAME}' (${NICO_SITE_UUID}, org ${NICO_ORG})"
else
    echo "WARNING: no Patroni primary found — skipping REST site seeding (site-agent inventory will be dropped until the site exists)" >&2
fi

# If a previous bootstrap bound the site-registration secret to a DIFFERENT
# UUID, delete it so the bootstrap Job re-registers under the resolved one
# instead of silently keeping the stale identity.
if kubectl get secret site-registration -n nico-rest &>/dev/null \
   && [[ -n "${_PRIOR_CLUSTER_ID}" && "${_PRIOR_CLUSTER_ID}" != "${NICO_SITE_UUID}" ]]; then
    echo "site-registration secret is bound to stale UUID ${_PRIOR_CLUSTER_ID} — deleting for re-bootstrap"
    kubectl delete secret site-registration -n nico-rest >/dev/null
fi

NICO_SITE_AGENT_ARGS=(
    --namespace nico-rest
    -f "${SCRIPT_DIR}/values/nico-site-agent.yaml"
    --set global.image.repository="${NICO_IMAGE_REGISTRY}"
    --set global.image.tag="${NICO_REST_IMAGE_TAG}"
)
# values/nico-site-agent.yaml names vault-nico-issuer; without Vault the
# client certificate comes from site-issuer, like the Core certificates
# (kind and group pinned with the name).
if ! "${INSTALL_VAULT}"; then
    NICO_SITE_AGENT_ARGS+=(
        --set "global.certificate.issuerRef.name=site-issuer"
        --set "global.certificate.issuerRef.kind=ClusterIssuer"
        --set "global.certificate.issuerRef.group=cert-manager.io"
    )
fi
if [[ -n "${REGISTRY_PULL_SECRET:-}" ]]; then
    NICO_SITE_AGENT_ARGS+=(
        --set "global.imagePullSecrets[0].name=image-pull-secret"
    )
fi

_SETUP_PHASE="[7i/7] NICo REST site-agent"
echo "=== [7i/7] NICo REST site-agent (site UUID: ${NICO_SITE_UUID}) ==="

# Pre-apply the Certificate resource so cert-manager issues the NICo gRPC client
# cert BEFORE the StatefulSet pod starts. Without this, there is a race: helm creates
# both the Certificate and the StatefulSet simultaneously, and the pod's
# GetInitialCertMD5() call fails because the secret hasn't been projected yet.
echo "Pre-applying NICo gRPC client certificate..."
# Issue the cert from the ClusterIssuer that also signs the NICo Core API
# certificate (vault-nico-issuer, or site-issuer with --skip-vault; both sign
# with the site-root CA) so that:
#   1. the NICo Core API trusts the site-agent's client cert (same CA)
#   2. the ca.crt in the secret is that CA, which the site-agent uses as
#      ServerCAPath to verify the NICo Core API server cert
# Use the same values file as the install step so the rendered Certificate is
# byte-for-byte identical — preventing cert-manager from re-issuing the cert.
helm template nico-rest-site-agent "${NICO_SITE_AGENT_CHART}" \
    "${NICO_SITE_AGENT_ARGS[@]}" \
    --show-only templates/certificate.yaml | kubectl apply -f -
# Add Helm ownership annotations so the subsequent helm install can adopt this resource
# instead of failing with "exists and cannot be imported into the current release".
kubectl annotate certificate/core-grpc-client-site-agent-certs -n nico-rest \
    "meta.helm.sh/release-name=nico-rest-site-agent" \
    "meta.helm.sh/release-namespace=nico-rest" --overwrite
kubectl label certificate/core-grpc-client-site-agent-certs -n nico-rest \
    "app.kubernetes.io/managed-by=Helm" --overwrite
echo "Waiting for cert-manager to issue core-grpc-client-site-agent-certs..."
kubectl wait --for=condition=Ready certificate/core-grpc-client-site-agent-certs \
    -n nico-rest --timeout=120s
echo "NICo gRPC client cert ready"

# Create per-site Temporal namespace BEFORE deploying site-agent.
# The site-agent panics immediately on startup if this namespace doesn't exist.
echo "Creating Temporal namespace for site ${NICO_SITE_UUID}..."
_TEMPORAL_ADDR="temporal-frontend.temporal:7233"
_TEMPORAL_TLS="--tls-cert-path /var/secrets/temporal/certs/server-interservice/tls.crt \
    --tls-key-path /var/secrets/temporal/certs/server-interservice/tls.key \
    --tls-ca-path /var/secrets/temporal/certs/server-interservice/ca.crt \
    --tls-server-name interservice.server.temporal.local"
_create_temporal_namespace "${NICO_SITE_UUID}"
_verify_temporal_namespaces "${NICO_SITE_UUID}"
echo "Temporal namespace ready"

# FLOW_GRPC_ENABLED toggles the site-agent's Flow gRPC client (see
# carbide-rest/site-agent/pkg/components/config/config_manager.go —
# strings.ToLower(env)=="true"). Without it, site-agent never opens a
# connection to the Flow pod deployed in phase 7h. Phase 7h has no skip flag
# and runs whenever REST is installed, so this is always on.
_FLOW_GRPC_ENABLED="true"

helm upgrade --install nico-rest-site-agent "${NICO_SITE_AGENT_CHART}" \
    "${NICO_SITE_AGENT_ARGS[@]}" \
    --set "envConfig.CLUSTER_ID=${NICO_SITE_UUID}" \
    --set "envConfig.TEMPORAL_SUBSCRIBE_NAMESPACE=${NICO_SITE_UUID}" \
    --set "envConfig.TEMPORAL_SUBSCRIBE_QUEUE=site" \
    --set "envConfig.FLOW_GRPC_ENABLED=${_FLOW_GRPC_ENABLED}" \
    --timeout 300s --wait
echo "NICo REST site-agent deployed and bootstrap complete (FLOW_GRPC_ENABLED=${_FLOW_GRPC_ENABLED})"

# Verify the site-agent's gRPC connection to NICo Core succeeded. The site-agent attempts
# the connection exactly once at startup with a 5-second deadline; if it
# fails for any transient reason the NicoClient stays nil permanently and
# all inventory activities panic.  Detect failure and restart the pod so it
# gets a fresh attempt with the same correct config.
_wait_for_site_agent_connection() {
    local _i _pod
    for _i in $(seq 1 24); do
        _pod="$(kubectl get pods -n nico-rest \
            -l "app.kubernetes.io/name=nico-rest-site-agent" \
            -o name 2>/dev/null | head -1 || true)"
        # Consume the log stream so pipefail cannot mistake SIGPIPE for failure.
        if [ -n "${_pod}" ] && \
           kubectl logs -n nico-rest "${_pod}" --since=5m 2>/dev/null \
               | grep -F "CoreGrpcClient: Successfully connected to server" >/dev/null; then
            echo "Site-agent successfully connected to NICo Core gRPC"
            return 0
        fi
        echo "  Waiting for gRPC connection (${_i}/24)..."
        sleep 5
    done
    return 1
}

echo "Verifying site-agent NICo Core gRPC connection..."
if ! _wait_for_site_agent_connection; then
    echo "WARNING: site-agent did not confirm gRPC connection — restarting pod for retry..."
    kubectl rollout restart statefulset/nico-rest-site-agent -n nico-rest
    kubectl rollout status statefulset/nico-rest-site-agent -n nico-rest --timeout=120s
    if ! _wait_for_site_agent_connection; then
        echo "WARNING: Could not confirm the site-agent's NICo Core gRPC connection after restart. Setup will continue; verify connectivity manually." >&2
    fi
fi

echo ""
# Vault resources retained in phase 5 come out after nothing references Vault.
_release_retained_vault_resources

echo ""
echo "========================================================================="
echo "  Setup complete"
echo "========================================================================="
echo ""
echo "  Quick health checks:"
echo "    kubectl get clusterissuer"
echo "    kubectl get secret nico-roots -n nico-system"
echo "    kubectl get pods -n nico-system"
echo "    kubectl get pods -n nico-rest"
echo "    kubectl get pods -n temporal"
echo ""
echo "  Next steps — see helm-prereqs/README.md, section 8:"
if [[ "${_KC_ENABLED:-false}" == "true" ]]; then
    echo "    • Acquiring a Keycloak access token     (helper: ${SCRIPT_DIR}/keycloak/get-token.sh)"
else
    echo "    • Acquiring an access token             (Keycloak disabled — use your own IdP)"
fi
echo "    • Setting up the NICo CLI against this cluster"
echo "    • Bootstrap the org and create your first site"
echo "    • Next: IP blocks and downstream resources"
echo ""
echo "  Keycloak deep-dive (realm, clients, roles): helm-prereqs/keycloak/README.md"
if "${_OBSERVABILITY_INSTALLED}"; then
    echo "  Grafana (observability): kubectl -n monitoring port-forward svc/obs-grafana 3000:80"
fi
if [[ -n "${_STANDALONE_PG_WORKLOADS:-}" ]]; then
    echo ""
    echo "  WARNING: the standalone postgres.postgres StatefulSet still serves ${_STANDALONE_PG_WORKLOADS}."
    echo "  It is deprecated and support for it will be removed in 2.5."
    echo "  ${_STANDALONE_PG_HINT}."
fi
echo "========================================================================="

_SETUP_PHASE="complete"  # signals _on_failure trap: clean exit, no prompt needed
