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
# preflight.sh — pre-flight checks for setup.sh
#
# Run standalone before setup.sh to catch configuration issues early:
#   bash ./preflight.sh
#
# Use the same DPF flags or environment as for setup.sh. When setup.sh
# sources preflight, it supplies the settings it has already resolved.
# -y accepts routine prompts. To bypass ordinary preflight errors explicitly,
# run bash ./preflight.sh --ignore-preflight-errors. Database safety errors
# always stop preflight.
#
# Checks (in order — fails fast so the most actionable issues appear first):
#   1. Environment variables:    presence and format
#   2. Required tools:           helm, helmfile, kubectl, jq, ssh-keygen
#                                Core VIP validation and the DPF CoreDNS
#                                default also need python3 + PyYAML.
#                                The default DPF image tag and --skip-vault
#                                also need a TOML parser (3.11 tomllib or tomli)
#   3. values/metallb-config.yaml: YAML, pools, advertisement mode, ASNs
#   3b. Site values completeness: no placeholder or empty required value
#   3c. Core values (--skip-vault): nothing in them makes nico-api need a Vault
#                                client: [secrets] in the site TOML, no Transit
#                                KMS provider, cert-manager flags, no issuer
#                                reference to vault-nico-issuer (check-vault-free.py);
#                                blocking: --ignore-preflight-errors cannot skip these findings
#   3d. DPF VIP and Kea hook IPs: IPv4-only checks of the Core values
#   4. Cluster reachability:     kubectl can reach the API server
#   4e. --skip-vault legacy markers: PSM/NSM hook resources whose cleanup needs
#                                Vault (blocking: --ignore-preflight-errors cannot skip this finding)
#   4f. --skip-vault consumers:    Deployments and Certificates that still reference
#                                Vault and that this run does not redeploy keep the
#                                Vault resources in nico-prereqs (warning)
#   4g. DPF upgrade source:      an installed DPF operator is on a release the
#                                operator this run installs upgrades from
#                                (warning: the installed version cannot be read,
#                                the DPFOperatorConfig has no status.version, or
#                                status.version is a prerelease of the operator
#                                image tag)
#   5. Node resources:           at least 3 schedulable (Ready + untainted) nodes
#   6. MetalLB BGPPeer nodes:    hostnames in config exist in the cluster
#   7. Per-node checks:          kernel params (sysctl) and DNS on every node
#   8. Temporal/Keycloak DB:     resolve useHaPostgres, check a migration to
#                                nico-pg-cluster wasn't skipped
#   9. Registry/image access:    registry host and rendered NICo image refs
#                                are reachable with the supplied credentials
#   10. NICo REST source/charts: in-tree rest-api/ and helm/rest/ are present
#
# Configurable:
#   NICO_CORE_IMAGE_NAME  — NICo Core image name under NICO_IMAGE_REGISTRY
#                           (default: nico; use nvmetal-carbide for legacy images)
#   PREFLIGHT_CHECK_IMAGE — image used for per-node pod checks (default: busybox:1.36)
#                           Override for air-gapped clusters:
#                           export PREFLIGHT_CHECK_IMAGE=my-registry.example.com/busybox:1.36
#   REGISTRY_PULL_USERNAME / REGISTRY_PULL_SECRET
#                         — credentials used by check 8 to validate pull access
#                           to the rendered NICo image refs (username defaults
#                           to $oauthtoken). Sent only to the NICO_IMAGE_REGISTRY
#                           host and the Bearer token endpoint it advertises;
#                           other registries are probed anonymously. When unset,
#                           auth/not-found/transport findings are warnings.
#
# Exit codes:
#   0 — checks passed, warnings accepted, or ordinary errors explicitly ignored
#   1 — hard failure or user declined to continue
# =============================================================================

# ---------------------------------------------------------------------------
# 0. Shell compatibility — must run under bash 3.2+ (macOS ships 3.2).
#    Catches `sh preflight.sh` / dash / ancient bash before cryptic errors.
# ---------------------------------------------------------------------------
if [ -z "${BASH_VERSION:-}" ]; then
    echo "ERROR: this script must be run under bash (not sh/dash/zsh)." >&2
    echo "  Try: bash ./setup.sh   (or source it from a bash shell)" >&2
    exit 1
fi
if [ "${BASH_VERSINFO[0]}" -lt 3 ] || \
   { [ "${BASH_VERSINFO[0]}" -eq 3 ] && [ "${BASH_VERSINFO[1]}" -lt 2 ]; }; then
    echo "ERROR: bash 3.2+ required (you have ${BASH_VERSION})." >&2
    echo "  On macOS: /bin/bash is 3.2 and works. If you're on something older," >&2
    echo "  install a newer bash: brew install bash" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# _vault_deployment_references, shared with health-check.sh.
# shellcheck source=vault-consumers.sh
source "${SCRIPT_DIR}/vault-consumers.sh"

# Detect whether we are being sourced or executed directly.
# return in a function always returns from the function, not the script —
# so we use _SOURCED inline at every exit point instead.
_SOURCED=false
[[ "${BASH_SOURCE[0]}" != "${0}" ]] && _SOURCED=true

# ---------------------------------------------------------------------------
# Standalone flags — when run directly (`./preflight.sh --skip-rest`) accept the
# same skip flags as setup.sh so the checks match the install you intend to run.
# When SOURCED by setup.sh these already arrive as exported SKIP_* env vars and
# setup.sh has consumed its own args, so this block is a no-op there.
# ---------------------------------------------------------------------------
if ! ${_SOURCED}; then
    IGNORE_PREFLIGHT_ERRORS=false
    # DPF is on by default; derive INSTALL_DPF from env, then let flags override.
    INSTALL_DPF="${INSTALL_DPF:-${NICO_INSTALL_DPF:-true}}"
    [[ "${NICO_SKIP_DPF:-false}" == "true" ]] && INSTALL_DPF=false
    INSTALL_RMS="${INSTALL_RMS:-${NICO_INSTALL_RMS:-true}}"
    [[ "${NICO_SKIP_RMS:-false}" == "true" ]] && INSTALL_RMS=false
    INSTALL_VAULT="${INSTALL_VAULT:-${NICO_INSTALL_VAULT:-true}}"
    [[ "${NICO_SKIP_VAULT:-false}" == "true" ]] && INSTALL_VAULT=false
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --skip-core)      SKIP_CORE=true ;;
            --skip-rest)      SKIP_REST=true ;;
            --skip-dpf)       INSTALL_DPF=false ;;
            --install-dpf)    INSTALL_DPF=true ;;
            --skip-rms)       INSTALL_RMS=false ;;
            --install-rms)    INSTALL_RMS=true ;;
            --skip-vault)     INSTALL_VAULT=false ;;
            --install-vault)  INSTALL_VAULT=true ;;
            -y|--yes)         AUTO_YES=true ;;
            --ignore-preflight-errors) IGNORE_PREFLIGHT_ERRORS=true ;;
            --core-values)    CORE_VALUES="$2"; shift ;;
            --metallb-config) METALLB_CONFIG="$2"; shift ;;
            *) ;;  # ignore unknown args when run standalone
        esac
        shift
    done
    # The Vault-free Core values checks run only when INSTALL_VAULT is exactly
    # false, so a misspelt value must not silently pass as "install Vault".
    # setup.sh validates the same way before sourcing this file.
    case "${INSTALL_VAULT}" in
        true|false) ;;
        *) echo "ERROR: INSTALL_VAULT (or NICO_INSTALL_VAULT) must be true or false (got '${INSTALL_VAULT}')." >&2; exit 1 ;;
    esac
    case "${NICO_SKIP_VAULT:-false}" in
        true|false) ;;
        *) echo "ERROR: NICO_SKIP_VAULT must be true or false (got '${NICO_SKIP_VAULT}')." >&2; exit 1 ;;
    esac
fi

ERRORS=()
WARNINGS=()
NICO_CORE_IMAGE_NAME="${NICO_CORE_IMAGE_NAME:-nico}"
# Errors that --ignore-preflight-errors cannot skip.
BLOCKING_ERRORS=()

_CORE_VALUES_CFG="${CORE_VALUES:-${SCRIPT_DIR}/values/nico-core.yaml}"
_CORE_VALUES_LABEL="${CORE_VALUES:-values/nico-core.yaml}"
_CORE_IMAGE_PULL_SECRETS=""

_collect_image_pull_secret_names() {
    awk '
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*imagePullSecrets:[[:space:]]*($|#)/ {
            in_block = 1
            block_indent = match($0, /[^ ]/) - 1
            next
        }
        in_block {
            if ($0 ~ /^[[:space:]]*($|#)/) next
            current_indent = match($0, /[^ ]/) - 1
            if (current_indent <= block_indent && $0 !~ /^[[:space:]]*-[[:space:]]*/) {
                in_block = 0
                next
            }
            if ($0 ~ /^[[:space:]]*-[[:space:]]*name:[[:space:]]*/) {
                name = $0
                sub(/^[[:space:]]*-[[:space:]]*name:[[:space:]]*/, "", name)
                sub(/[[:space:]]*#.*$/, "", name)
                gsub(/["\047]/, "", name)
                gsub(/^[[:space:]]+|[[:space:]]+$/, "", name)
                if (length(name) > 0) print name
            }
        }
    ' "$1" | sort -u
}

_collect_literal_image_refs() {
    sed -E '/^[[:space:]]*#/d' "$1" | awk '
        /^[[:space:]]*image:[[:space:]]*/ {
            image = $0
            sub(/^[[:space:]]*image:[[:space:]]*/, "", image)
            sub(/[[:space:]]*#.*$/, "", image)
            gsub(/["\047]/, "", image)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", image)
            if (image !~ /^[^[:space:]]+\/[^[:space:]]+:[^[:space:]]+$/) next
            # Only refs whose first component is a registry host (contains a
            # dot or port, or is localhost) map to a /v2 endpoint we can
            # probe; Docker Hub shorthand like "org/image:tag" does not.
            host = image
            sub(/\/.*$/, "", host)
            if (host ~ /[.:]/ || host == "localhost") print image
        }
    ' | sort -u
}

_registry_auth_param() {
    local _challenge="$1"
    local _key="$2"
    printf "%s\n" "${_challenge}" | sed -nE "s/.*${_key}=\"([^\"]+)\".*/\1/p" | head -1
}

_registry_transport_detail() {
    local _curl_rc="$1"
    case "${_curl_rc}" in
        6)  echo "DNS resolution failed" ;;
        7)  echo "connection failed" ;;
        28) echo "connection timed out" ;;
        35|51|58|60) echo "TLS/certificate failure" ;;
        *)  echo "curl exited ${_curl_rc}" ;;
    esac
}

_record_registry_transport_issue() {
    local _label="$1"
    local _image_ref="$2"
    local _detail="$3"
    local _stderr="$4"
    local _creds_in_use="$5"
    local _msg="${_label} '${_image_ref}' could not be checked: ${_detail}"
    [[ -n "${_stderr}" ]] && _msg="${_msg} (${_stderr})"

    if [[ -n "${_creds_in_use}" ]]; then
        ERRORS+=("${_msg}")
    else
        WARNINGS+=("${_msg}; preflight has no registry credentials for this host, so setup may still work if images are public, preloaded, or existing imagePullSecrets are valid")
    fi
}

_curl_registry_manifest() {
    local _url="$1"
    local _header_file="$2"
    local _err_file="$3"
    local _bearer_token="$4"
    local _secret="$5"
    local _username="${REGISTRY_PULL_USERNAME:-\$oauthtoken}"
    local _accept="application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"
    local _auth_args=()

    if [[ -n "${_bearer_token}" ]]; then
        _auth_args=(-H "Authorization: Bearer ${_bearer_token}")
    elif [[ -n "${_secret}" ]]; then
        _auth_args=(--user "${_username}:${_secret}")
    fi

    # HEAD is the spec'd existence probe and does not count as a pull
    # against registry rate limits, unlike GET.
    curl --silent --show-error --location --head \
        --connect-timeout 5 --max-time 20 \
        -H "Accept: ${_accept}" \
        -D "${_header_file}" \
        -o /dev/null \
        -w "%{http_code}" \
        "${_auth_args[@]}" \
        "${_url}" \
        2>"${_err_file}"
}

_validate_image_manifest_access() {
    local _image_ref="$1"
    local _label="$2"
    local _not_found_hint="${3:-}"
    local _image_no_tag _tag _registry _repo _url
    local _header_file _err_file _token_file
    local _http_code _curl_rc _stderr
    local _www_auth _realm _service _scope _token_json _token _token_code _token_rc
    local _username="${REGISTRY_PULL_USERNAME:-\$oauthtoken}"

    # Digest-pinned refs (repo@sha256:...) resolve through the same
    # /v2/<repo>/manifests/<reference> endpoint as tags.
    if [[ "${_image_ref}" == *@* ]]; then
        _image_no_tag="${_image_ref%%@*}"
        _tag="${_image_ref#*@}"
    else
        _image_no_tag="${_image_ref%:*}"
        _tag="${_image_ref##*:}"
    fi
    # A "/" in _tag means the only colon belonged to a registry port and the
    # ref has no tag at all (e.g. registry:5000/repo).
    if [[ "${_image_no_tag}" == "${_image_ref}" || -z "${_tag}" || "${_tag}" == */* || "${_image_no_tag}" != */* ]]; then
        ERRORS+=("${_label} '${_image_ref}' is not a fully-qualified image reference (expected registry/repository:tag)")
        return
    fi

    _registry="${_image_no_tag%%/*}"
    _repo="${_image_no_tag#*/}"
    _url="https://${_registry}/v2/${_repo}/manifests/${_tag}"

    # Only offer REGISTRY_PULL_SECRET to the registry it was provided for
    # (the NICO_IMAGE_REGISTRY host). Refs pointing at other hosts — or any
    # host when no secret is set — are probed anonymously, so the secret is
    # never sent to unrelated registries and registries that do not require
    # auth just answer 200. Failures without credentials stay warnings.
    local _host_secret=""
    if [[ -n "${REGISTRY_PULL_SECRET:-}" && "${_registry}" == "${NICO_IMAGE_REGISTRY%%/*}" ]]; then
        _host_secret="${REGISTRY_PULL_SECRET}"
    fi

    _header_file="$(mktemp)"
    _err_file="$(mktemp)"
    _token_file="$(mktemp)"

    if _http_code="$(_curl_registry_manifest "${_url}" "${_header_file}" "${_err_file}" "" "${_host_secret}")"; then
        _curl_rc=0
    else
        _curl_rc=$?
    fi

    if [[ "${_curl_rc}" -ne 0 ]]; then
        _stderr="$(cat "${_err_file}" 2>/dev/null || true)"
        rm -f "${_header_file}" "${_err_file}" "${_token_file}"
        _record_registry_transport_issue "${_label}" "${_image_ref}" "$(_registry_transport_detail "${_curl_rc}")" "${_stderr}" "${_host_secret}"
        return
    fi

    if [[ "${_http_code}" == "401" ]]; then
        _www_auth="$(grep -i '^WWW-Authenticate:' "${_header_file}" 2>/dev/null | head -1 | sed 's/^[^:]*:[[:space:]]*//' | tr -d '\r')"
        if printf "%s" "${_www_auth}" | grep -qi '^Bearer '; then
            _realm="$(_registry_auth_param "${_www_auth}" "realm")"
            _service="$(_registry_auth_param "${_www_auth}" "service")"
            _scope="$(_registry_auth_param "${_www_auth}" "scope")"
            [[ -z "${_scope}" ]] && _scope="repository:${_repo}:pull"

            if [[ -n "${_realm}" ]]; then
                local _token_auth_args=()
                if [[ -n "${_host_secret}" ]]; then
                    _token_auth_args=(--user "${_username}:${_host_secret}")
                fi
                if _token_code="$(curl --silent --show-error --location \
                    --connect-timeout 5 --max-time 20 \
                    --get \
                    --data-urlencode "service=${_service}" \
                    --data-urlencode "scope=${_scope}" \
                    -o "${_token_file}" \
                    -w "%{http_code}" \
                    "${_token_auth_args[@]}" \
                    "${_realm}" 2>"${_err_file}")"; then
                    _token_rc=0
                else
                    _token_rc=$?
                fi

                if [[ "${_token_rc}" -ne 0 ]]; then
                    _stderr="$(cat "${_err_file}" 2>/dev/null || true)"
                    rm -f "${_header_file}" "${_err_file}" "${_token_file}"
                    _record_registry_transport_issue "${_label}" "${_image_ref}" "$(_registry_transport_detail "${_token_rc}")" "${_stderr}" "${_host_secret}"
                    return
                fi

                # Classify the token response before retrying the manifest so
                # a broken token endpoint is not misreported as bad credentials.
                case "${_token_code}" in
                    2??)
                        _token_json="$(cat "${_token_file}" 2>/dev/null || true)"
                        _token="$(printf "%s" "${_token_json}" | jq -r '.token // .access_token // empty' 2>/dev/null || true)"
                        if [[ -z "${_token}" ]]; then
                            rm -f "${_header_file}" "${_err_file}" "${_token_file}"
                            _record_registry_transport_issue "${_label}" "${_image_ref}" "token endpoint returned HTTP ${_token_code} without a usable token" "" "${_host_secret}"
                            return
                        fi
                        : > "${_header_file}"
                        : > "${_err_file}"
                        if _http_code="$(_curl_registry_manifest "${_url}" "${_header_file}" "${_err_file}" "${_token}" "")"; then
                            _curl_rc=0
                        else
                            _curl_rc=$?
                        fi
                        if [[ "${_curl_rc}" -ne 0 ]]; then
                            _stderr="$(cat "${_err_file}" 2>/dev/null || true)"
                            rm -f "${_header_file}" "${_err_file}" "${_token_file}"
                            _record_registry_transport_issue "${_label}" "${_image_ref}" "$(_registry_transport_detail "${_curl_rc}")" "${_stderr}" "${_host_secret}"
                            return
                        fi
                        ;;
                    401|403)
                        _http_code="${_token_code}"
                        ;;
                    *)
                        rm -f "${_header_file}" "${_err_file}" "${_token_file}"
                        _record_registry_transport_issue "${_label}" "${_image_ref}" "token endpoint returned HTTP ${_token_code}" "" "${_host_secret}"
                        return
                        ;;
                esac
            fi
        fi
    fi

    rm -f "${_header_file}" "${_err_file}" "${_token_file}"

    case "${_http_code}" in
        200)
            return
            ;;
        401|403)
            if [[ -n "${_host_secret}" ]]; then
                ERRORS+=("${_label} '${_image_ref}' is not pullable with REGISTRY_PULL_USERNAME/REGISTRY_PULL_SECRET (HTTP ${_http_code}: unauthorized or forbidden)")
            else
                WARNINGS+=("${_label} '${_image_ref}' requires registry authentication (HTTP ${_http_code}); preflight has no credentials for registry '${_registry}', so pull permission could not be validated")
            fi
            ;;
        404)
            if [[ -n "${_host_secret}" ]]; then
                ERRORS+=("${_label} '${_image_ref}' was not found (HTTP 404) - check NICO_IMAGE_REGISTRY, NICO_CORE_IMAGE_TAG, and repository access${_not_found_hint}")
            else
                WARNINGS+=("${_label} '${_image_ref}' was not found (HTTP 404); setup may still work if the image is preloaded${_not_found_hint}")
            fi
            ;;
        5??)
            if [[ -n "${_host_secret}" ]]; then
                ERRORS+=("${_label} '${_image_ref}' registry returned HTTP ${_http_code}; setup would likely fail while pulling this image")
            else
                WARNINGS+=("${_label} '${_image_ref}' registry returned HTTP ${_http_code}; setup may fail while pulling this image unless it is preloaded")
            fi
            ;;
        000)
            _record_registry_transport_issue "${_label}" "${_image_ref}" "connection failed" "" "${_host_secret}"
            ;;
        *)
            ERRORS+=("${_label} '${_image_ref}' registry returned unexpected HTTP ${_http_code}")
            ;;
    esac
}

_validate_nico_core_image_access() {
    local _core_image_ref _literal_image_ref

    if [[ "${SKIP_CORE:-false}" == "true" || -z "${NICO_IMAGE_REGISTRY:-}" || -z "${NICO_CORE_IMAGE_TAG:-}" ]]; then
        return
    fi

    _core_image_ref="${NICO_IMAGE_REGISTRY%/}/${NICO_CORE_IMAGE_NAME}:${NICO_CORE_IMAGE_TAG}"
    _validate_image_manifest_access "${_core_image_ref}" "Rendered NICo Core image" \
        "; check NICO_CORE_IMAGE_NAME (nvmetal-carbide in registries that use the legacy Core image name)"

    if [[ -f "${_CORE_VALUES_CFG}" ]]; then
        while IFS= read -r _literal_image_ref; do
            [[ -z "${_literal_image_ref}" ]] && continue
            [[ "${_literal_image_ref}" == "${_core_image_ref}" ]] && continue
            _validate_image_manifest_access "${_literal_image_ref}" "NICo Core values image"
        done < <(_collect_literal_image_refs "${_CORE_VALUES_CFG}")
    fi
}

if [[ "${SKIP_CORE:-false}" != "true" ]]; then
    if [[ -f "${_CORE_VALUES_CFG}" ]]; then
        _CORE_IMAGE_PULL_SECRETS="$(_collect_image_pull_secret_names "${_CORE_VALUES_CFG}")"
    else
        ERRORS+=("${_CORE_VALUES_LABEL} not found — pass --core-values <file> or restore helm-prereqs/values/nico-core.yaml")
    fi
fi

# ---------------------------------------------------------------------------
# Cleanup: remove any temp pods created by per-node checks
# ---------------------------------------------------------------------------
_PREFLIGHT_PODS=()
_PREFLIGHT_NS="kube-system"

_cleanup_preflight_pods() {
    [[ ${#_PREFLIGHT_PODS[@]} -eq 0 ]] && return
    kubectl delete pod "${_PREFLIGHT_PODS[@]}" \
        -n "${_PREFLIGHT_NS}" --ignore-not-found --wait=false >/dev/null 2>&1 || true
}

# ---------------------------------------------------------------------------
# 1. Environment variables — presence
# ---------------------------------------------------------------------------
if [[ -z "${REGISTRY_PULL_SECRET:-}" ]]; then
    if [[ "${SKIP_CORE:-false}" == "true" && "${SKIP_REST:-false}" == "true" ]]; then
        WARNINGS+=("REGISTRY_PULL_SECRET is not set  (imagepullsecret creation will be skipped)")
    else
        WARNINGS+=("REGISTRY_PULL_SECRET is not set  (setup.sh will not create imagepullsecret; images must be public, preloaded, or use existing imagePullSecrets)")
    fi
fi

if [[ "${SKIP_CORE:-false}" != "true" || "${SKIP_REST:-false}" != "true" ]]; then
    [[ -z "${NICO_IMAGE_REGISTRY:-}" ]] && \
        ERRORS+=("NICO_IMAGE_REGISTRY is not set    (container registry, e.g. my-registry.example.com/nico)")
fi

[[ "${SKIP_CORE:-false}" != "true" && -z "${NICO_CORE_IMAGE_TAG:-}" ]] && \
    ERRORS+=("NICO_CORE_IMAGE_TAG is not set    (NICo Core image tag, e.g. v2025.12.30)")

[[ "${SKIP_REST:-false}" != "true" && -z "${NICO_REST_IMAGE_TAG:-}" ]] && \
    ERRORS+=("NICO_REST_IMAGE_TAG is not set    (NICo REST image tag, e.g. v1.0.4)")

# Environment variables — format validation
_UUID_RE='^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$'

# NICO_IMAGE_REGISTRY must not include a protocol prefix
if [[ -n "${NICO_IMAGE_REGISTRY:-}" ]] && [[ "${NICO_IMAGE_REGISTRY}" =~ ^https?:// ]]; then
    ERRORS+=("NICO_IMAGE_REGISTRY must not include a protocol prefix — remove 'https://' or 'http://'")
fi

# NICO_CORE_IMAGE_NAME is one repository path component under NICO_IMAGE_REGISTRY.
if [[ "${SKIP_CORE:-false}" != "true" ]] && \
   [[ ! "${NICO_CORE_IMAGE_NAME}" =~ ^[a-z0-9][a-z0-9._-]*$ ]]; then
    ERRORS+=("NICO_CORE_IMAGE_NAME='${NICO_CORE_IMAGE_NAME}' is not a valid image name — use one lowercase path component without a tag (e.g. nico or nvmetal-carbide)")
fi

# NICO_SITE_UUID must be a valid UUID if set (used as Temporal namespace + CLUSTER_ID)
if [[ -n "${NICO_SITE_UUID:-}" ]]; then
    if [[ ! "${NICO_SITE_UUID}" =~ ${_UUID_RE} ]]; then
        ERRORS+=("NICO_SITE_UUID='${NICO_SITE_UUID}' is not a valid UUID — the site-agent will fatal on startup (generate one with: python3 -c 'import uuid; print(uuid.uuid4())')")
    fi
fi

# REGISTRY_PULL_SECRET should not be an obvious placeholder
if [[ -n "${REGISTRY_PULL_SECRET:-}" ]]; then
    if [[ "${REGISTRY_PULL_SECRET}" =~ ^(<|your|placeholder|changeme|xxx|TODO) ]]; then
        WARNINGS+=("REGISTRY_PULL_SECRET looks like a placeholder value — set it to your actual registry pull secret")
    fi
fi

# KUBECONFIG file must exist if explicitly set
if [[ -n "${KUBECONFIG:-}" && ! -f "${KUBECONFIG}" ]]; then
    ERRORS+=("KUBECONFIG='${KUBECONFIG}' does not exist — check the path to your cluster kubeconfig")
fi

# Prints nico-dhcp.config.kea.hookParameters.nameservers from core values file
# $1. Prints nothing when the file or value is missing.
_kea_nameservers() {
    [[ -f "$1" ]] && command -v python3 &>/dev/null || return 0
    python3 - "$1" <<'PY' 2>/dev/null || true
import sys, yaml
v = yaml.safe_load(open(sys.argv[1], encoding="utf-8")) or {}
for k in ("nico-dhcp", "config", "kea", "hookParameters", "nameservers"):
    v = v.get(k) if isinstance(v, dict) else None
print(v if isinstance(v, str) else "")
PY
}

# Prints $1 with commas and runs of white space turned into single spaces.
_space_separated() {
    local _parts
    read -r -a _parts <<< "${1//[,[:space:]]/ }"
    echo "${_parts[*]:-}"
}

# Release line of the DPF operator in dpf-versions.toml, and the only other
# line that operator upgrades from (LastReleasedDPFGAVersion in
# NVIDIA/doca-platform internal/release/version.go). Update both with
# dpf-versions.toml. tests/dpf-versions_test.sh checks only the first.
_DPF_PINNED_LINE="30.0"
_DPF_UPGRADE_SOURCE_LINE="26.8"

# Sets _DPF_TARGET_TAG to the operator image tag setup.sh installs:
# NICO_DPF_IMAGE_TAG, or the version in dpf-versions.toml, which needs a TOML
# parser. Records an error and leaves it empty when that cannot be read.
_resolve_dpf_target_tag() {
    local _version
    _DPF_TARGET_TAG="${NICO_DPF_IMAGE_TAG:-}"
    [[ -z "${_DPF_TARGET_TAG}" ]] || return 0
    if command -v python3 &>/dev/null \
        && _version="$(python3 "${SCRIPT_DIR}/read-dpf-version.py" 2>/dev/null)"; then
        _DPF_TARGET_TAG="v${_version}"
    else
        ERRORS+=("DPF requires python3 with a TOML parser (Python 3.11 or later, or the tomli package) to read the default operator image tag from dpf-versions.toml - install one, set NICO_DPF_IMAGE_TAG, or pass --skip-dpf")
    fi
    return 0
}

# Prints "<name>:<status.version>" of the DPFOperatorConfig (the version part
# may be empty), or nothing when the CRD or the object is absent. Fails when
# the cluster cannot be read.
_dpf_installed_version() {
    local _crd
    _crd="$(kubectl get crd dpfoperatorconfigs.operator.dpu.nvidia.com \
        --ignore-not-found -o name 2>/dev/null)" || return 1
    [[ -n "${_crd}" ]] || return 0
    kubectl get dpfoperatorconfigs.operator.dpu.nvidia.com dpfoperatorconfig \
        -n dpf-operator-system --ignore-not-found \
        -o jsonpath='{.metadata.name}:{.status.version}' 2>/dev/null
}

# Records an error when the installed DPF operator is on a release line that
# the operator this run installs ($1, its image tag) does not upgrade from.
# Warns when the installed version cannot be read, when the DPFOperatorConfig
# reports no status.version, or when it reports a prerelease of $1, which
# nico-api treats as below it. A tag on another release line, or without a
# release, is left to that operator's own validation.
_check_dpf_upgrade_source() {
    local _target="$1" _state _installed
    [[ "${_target#v}" == "${_DPF_PINNED_LINE}."* ]] || return 0
    if ! _state="$(_dpf_installed_version)"; then
        WARNINGS+=("Could not read DPFOperatorConfig dpf-operator-system/dpfoperatorconfig to check the installed DPF version - the ${_target} operator upgrades only from v${_DPF_UPGRADE_SOURCE_LINE}.x and v${_DPF_PINNED_LINE}.x (docs/manuals/upgrade.md, section \"DPF Upgrade Source\")")
        return 0
    fi
    [[ -n "${_state}" ]] || return 0
    _installed="${_state#*:}"
    if [[ -z "${_installed}" ]]; then
        WARNINGS+=("DPFOperatorConfig dpf-operator-system/dpfoperatorconfig has no status.version, so the installed DPF version cannot be checked - the ${_target} operator upgrades only from v${_DPF_UPGRADE_SOURCE_LINE}.x and v${_DPF_PINNED_LINE}.x (docs/manuals/upgrade.md, section \"DPF Upgrade Source\")")
        return 0
    fi
    case "${_installed#v}" in
        "${_target#v}-"*)
            WARNINGS+=("DPFOperatorConfig dpf-operator-system/dpfoperatorconfig reports DPF ${_installed} (status.version), a prerelease of ${_target} - nico-api treats a prerelease as below ${_target} by semver precedence and does not start on it, so the ${_target} operator must finish its upgrade first (docs/manuals/upgrade.md, section \"DPF Upgrade Source\")")
            return 0 ;;
        "${_DPF_PINNED_LINE}."* | "${_DPF_UPGRADE_SOURCE_LINE}."*) return 0 ;;
    esac
    ERRORS+=("DPFOperatorConfig dpf-operator-system/dpfoperatorconfig reports DPF ${_installed} (status.version). The ${_target} operator that setup.sh installs upgrades only from v${_DPF_UPGRADE_SOURCE_LINE}.x and v${_DPF_PINNED_LINE}.x. A DPF older than v${_DPF_UPGRADE_SOURCE_LINE}.x would stay at its version and nico-api would not start - in that case upgrade DPF to v${_DPF_UPGRADE_SOURCE_LINE}.x first (docs/manuals/upgrade.md, section \"DPF Upgrade Source\")")
    return 0
}

_dpf_existing_kubeconfig_error() {
    local _file="$1" _summary _problems _tab=$'\t'
    if ! _summary="$(kubectl config view --kubeconfig "${_file}" --minify --flatten --raw -o json 2>/dev/null \
        | jq -r '(.clusters[0].cluster // {}) as $c | (.users[0].user // {}) as $u
            | "ok\t" + ([
                (if ($c.server // "") == "" then "no API server address" else empty end),
                (if ($c["certificate-authority-data"] // "") == "" then "no embedded certificate-authority-data" else empty end),
                (if ($u.exec // $u["auth-provider"]) != null then "a client credential plugin (exec or auth-provider)" else empty end),
                (if ($u.tokenFile // "") != "" then "a token file (tokenFile)" else empty end),
                (if ($u.token // "") == "" and (($u["client-certificate-data"] // "") == "" or ($u["client-key-data"] // "") == "")
                    then "no embedded token or client certificate and key" else empty end)
              ] | join(", "))' 2>/dev/null)" || [[ "${_summary}" != "ok${_tab}"* ]]; then
        echo "NICO_DPF_EXISTING_CLUSTER_KUBECONFIG='${_file}' is not a kubeconfig with a current context - point it at the existing DPU cluster's admin kubeconfig"
        return 0
    fi
    _problems="${_summary#ok"${_tab}"}"
    [[ -z "${_problems}" ]] || \
        echo "NICO_DPF_EXISTING_CLUSTER_KUBECONFIG='${_file}': its current context has ${_problems} - DPF needs the API server address, the cluster CA, and credentials embedded in the kubeconfig (docs/manuals/dpf.md §3.3)"
    return 0
}

_check_dpf_existing_cluster() {
    local _file="$1" _error _can_i
    _error="$(_dpf_existing_kubeconfig_error "${_file}")"
    if [[ -n "${_error}" ]]; then
        BLOCKING_ERRORS+=("${_error}")
        return 0
    fi
    _can_i="$(kubectl --kubeconfig "${_file}" --request-timeout=20s \
        auth can-i '*' '*' --all-namespaces 2>/dev/null || true)"
    case "${_can_i}" in
        yes) ;;
        no*) ERRORS+=("NICO_DPF_EXISTING_CLUSTER_KUBECONFIG='${_file}' is not cluster-admin on the existing DPU cluster - DPF needs cluster-admin there") ;;
        *) WARNINGS+=("Could not reach the existing DPU cluster with NICO_DPF_EXISTING_CLUSTER_KUBECONFIG='${_file}' from this host - the DPF operator in this cluster and the DPUs must reach its API server") ;;
    esac
    return 0
}

_check_dpf_cluster_mode() {
    local _installed _crd _secret="carbide-dpf-cluster-existing-kubeconfig"
    if ! _installed="$(kubectl get dpuclusters.provisioning.dpu.nvidia.com carbide-dpf-cluster \
        -n dpf-operator-system --ignore-not-found \
        -o jsonpath='{.spec.type}{"|"}{.spec.kubeconfig}' 2>/dev/null)"; then
        if _crd="$(kubectl get crd dpuclusters.provisioning.dpu.nvidia.com \
            --ignore-not-found -o name 2>/dev/null)" && [[ -z "${_crd}" ]]; then
            return 0
        fi
        BLOCKING_ERRORS+=("Could not read DPUCluster dpf-operator-system/carbide-dpf-cluster to check which DPU cluster it uses, and setup.sh changes the DPF configuration for one mode - check access to this cluster and rerun")
        return 0
    fi
    [[ -n "${_installed}" ]] || return 0
    if [[ -n "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG:-}" ]]; then
        [[ "${_installed}" == "static|${_secret}" ]] && return 0
        BLOCKING_ERRORS+=("DPUCluster dpf-operator-system/carbide-dpf-cluster is installed with type '${_installed%%|*}' and kubeconfig '${_installed#*|}'. NICO_DPF_EXISTING_CLUSTER_KUBECONFIG applies type static with kubeconfig ${_secret}, and DPF does not let spec.kubeconfig change - unset NICO_DPF_EXISTING_CLUSTER_KUBECONFIG, or delete that DPUCluster and its DPUs first")
    else
        [[ "${_installed%%|*}" == "kamaji" ]] && return 0
        BLOCKING_ERRORS+=("DPUCluster dpf-operator-system/carbide-dpf-cluster is installed with type '${_installed%%|*}' and kubeconfig '${_installed#*|}'. Without NICO_DPF_EXISTING_CLUSTER_KUBECONFIG setup.sh switches DPF to a Kamaji DPU cluster and leaves those DPUs behind - set NICO_DPF_EXISTING_CLUSTER_KUBECONFIG to that cluster's admin kubeconfig, or delete that DPUCluster and its DPUs first")
    fi
    return 0
}

# A phase that installs from a pinned helm-prereqs/<name> submodule needs git
# and a record of the pinned commit: the gitlink in a git checkout of this
# repository, or the helm-prereqs/<name>.pin file shipped with the packaged
# chart (setup.sh clones that commit). A source tarball has neither, so fail
# here rather than in setup.sh after earlier phases have already changed the
# cluster.
#   $1 phase label   $2 submodule name   $3 local-source override   $4 skip flag
_check_pinned_submodule() {
    local _phase="$1" _name="$2" _override="$3" _skip="$4"
    if ! command -v git &>/dev/null; then
        ERRORS+=("${_phase} requires 'git' to fetch the pinned ${_name} source - install it, set ${_override}, or pass ${_skip}")
    elif ! git -C "${SCRIPT_DIR}/.." ls-files -s -- "helm-prereqs/${_name}" 2>/dev/null | grep -q '^160000 ' && \
         ! grep -qE '^[0-9a-f]{40}$' "${SCRIPT_DIR}/${_name}.pin" 2>/dev/null; then
        ERRORS+=("${_phase} requires the pinned helm-prereqs/${_name} commit: a git checkout of this repository recording the submodule, or the helm-prereqs/${_name}.pin file from the packaged chart (a source tarball has neither) - run from a git clone or the packaged chart, set ${_override}, or pass ${_skip}")
    fi
}

# RMS requirements. RMS installs by default; these apply unless --skip-rms
# (NICO_SKIP_RMS=true / NICO_INSTALL_RMS=false), which clears INSTALL_RMS.
if [[ "${INSTALL_RMS:-true}" == "true" ]]; then
    [[ -n "${NICO_RMS_CHART:-}" ]] || \
        _check_pinned_submodule RMS nv-rms 'NICO_RMS_CHART=<clone>/helm' --skip-rms
    [[ -z "${NICO_RMS_IMAGE_TAG:-}" ]] && \
        ERRORS+=("NICO_RMS_IMAGE_TAG is not set    (RMS API server image tag; the rack-manager chart fails at render without one — required unless --skip-rms)")
    # The default rms-api image is entitlement-gated on NGC; without a key the
    # pod lands in ImagePullBackOff. A mirror override lifts the requirement.
    if [[ -z "${NICO_RMS_NGC_API_KEY:-${REGISTRY_PULL_SECRET:-}}" && \
          -z "${NICO_RMS_IMAGE_REPO:-}" ]]; then
        ERRORS+=("NICO_RMS_NGC_API_KEY / REGISTRY_PULL_SECRET not set - the default rms-api image is entitlement-gated on NGC; set a key, or point NICO_RMS_IMAGE_REPO at your own mirror")
    fi
    # Even with a key set: the default image path needs NGC rms-dev org
    # entitlement, which standard site keys do not carry. Most sites should
    # build or mirror the image into their own registry instead (README:
    # "Building the RMS image") and set NICO_RMS_IMAGE_REPO.
    if [[ -z "${NICO_RMS_IMAGE_REPO:-}" ]]; then
        WARNINGS+=("NICO_RMS_IMAGE_REPO not set - the default rms-api image (nvcr.io/0837451325059433/rms-dev/rms-api) requires NGC rms-dev entitlement, which most site keys lack. If the pull lands in ImagePullBackOff, build/mirror the image into your registry (helm-prereqs/README.md: Building the RMS image)")
    fi
fi

# DPF requirements. DPF installs by default; these apply unless --skip-dpf
# (NICO_SKIP_DPF=true / NICO_INSTALL_DPF=false), which clears INSTALL_DPF.
if [[ "${INSTALL_DPF:-true}" == "true" ]]; then
    [[ -n "${NICO_DPF_SRC:-}" ]] || \
        _check_pinned_submodule DPF doca-platform 'NICO_DPF_SRC=<clone>' --skip-dpf
    if [[ -n "${NICO_DPF_SRC:-}" && ! -d "${NICO_DPF_SRC}/deploy/charts/dpf-operator" ]]; then
        ERRORS+=("NICO_DPF_SRC='${NICO_DPF_SRC}' has no deploy/charts/dpf-operator - point it at a NVIDIA/doca-platform checkout")
    fi
    command -v envsubst &>/dev/null || \
        ERRORS+=("DPF requires 'envsubst' (gettext) to render DPF manifests — install it, or pass --skip-dpf")
    _resolve_dpf_target_tag
    if [[ -n "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG:-}" ]]; then
        if [[ ! -r "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG}" || ! -s "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG}" ]]; then
            ERRORS+=("NICO_DPF_EXISTING_CLUSTER_KUBECONFIG='${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG}' is not a readable, non-empty file    (admin kubeconfig of the existing DPU cluster)")
        fi
        for _v in NICO_DPF_DPU_INTERFACE NICO_DPF_DPU_CLUSTER_VIP NICO_DPF_METALLB_POOL NICO_DPF_CP_LABEL_VALUE; do
            if [[ -n "${!_v:-}" ]]; then
                WARNINGS+=("${_v} is set but unused - with NICO_DPF_EXISTING_CLUSTER_KUBECONFIG the DPUs join the existing cluster through its API server, with no keepalived VIP")
            fi
        done
    else
        [[ -z "${NICO_DPF_DPU_INTERFACE:-}" ]] && \
            ERRORS+=("NICO_DPF_DPU_INTERFACE is not set    (controller interface for the DPU cluster keepalived VIP; required unless --skip-dpf)")
        [[ -z "${NICO_DPF_DPU_CLUSTER_VIP:-}" ]] && \
            ERRORS+=("NICO_DPF_DPU_CLUSTER_VIP is not set    (VIP the DPUs use to reach their control plane; required unless --skip-dpf)")
    fi
    # The DPU cluster CoreDNS otherwise forwards to the host node's resolv.conf,
    # which usually does not serve the .forge zone. Default to the DHCP resolver.
    # Kept in a private variable so that sourcing this file does not turn the
    # default into an override in the operator's shell.
    _DPF_COREDNS_UPSTREAM="$(_space_separated "${NICO_DPF_COREDNS_UPSTREAM:-}")"
    [[ -n "${_DPF_COREDNS_UPSTREAM}" ]] || \
        _DPF_COREDNS_UPSTREAM="$(_space_separated "$(_kea_nameservers "${_CORE_VALUES_CFG}")")"
    [[ -z "${_DPF_COREDNS_UPSTREAM}" ]] && \
        ERRORS+=("NICO_DPF_COREDNS_UPSTREAM is not set and no nico-dhcp.config.kea.hookParameters.nameservers value was found in ${_CORE_VALUES_LABEL} - set nameservers there (reading the file needs python3 with PyYAML), pass --core-values <file>, or export NICO_DPF_COREDNS_UPSTREAM    (resolver serving .forge for the DPU cluster CoreDNS; required unless --skip-dpf)")
    if [[ -z "${NICO_DPF_NGC_API_KEY:-${REGISTRY_PULL_SECRET:-}}" ]]; then
        WARNINGS+=("NICO_DPF_NGC_API_KEY / REGISTRY_PULL_SECRET not set — the DPF operator + public DOCA images still pull anonymously, but the Argo repo secrets are skipped, so the private NICo DPUService charts (carbide) won't authenticate unless you mirror/build them into your own registry")
    fi
    if [[ "${NICO_MANAGE_DEFAULT_STORAGE_CLASS:-true}" == "false" && -z "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG:-}" ]]; then
        WARNINGS+=("DPF (default) with NICO_MANAGE_DEFAULT_STORAGE_CLASS=false — Kamaji's etcd PVCs use the local-path StorageClass; ensure a usable StorageClass exists")
    fi
    # Validate the site config actually enables [dpf] *before* setup.sh installs
    # the whole DPF prereq stack. Without this, a --core-values file with a
    # missing/commented [dpf] block passes preflight and aborts only in phase 6,
    # after argo-cd, kamaji, NFD, the operator and its CRs are already installed,
    # leaving a half-provisioned cluster. This mirrors setup.sh's rendered-values
    # guard, but it is a pure function of the static file so it can run up front.
    if [[ "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
        # Reproduce setup.sh's DPF rendering: the default file ships the [dpf]
        # block '#dpf# '-commented (uncomment it); a --core-values file is
        # expected to carry a live [dpf] block already.
        if [[ -n "${CORE_VALUES:-}" ]]; then
            _dpf_values_src="$(cat "${_CORE_VALUES_CFG}")"
        else
            _dpf_values_src="$(sed -E 's/^([[:space:]]*)#dpf# ?/\1/' "${_CORE_VALUES_CFG}")"
        fi
        _dpf_enabled_val="$(printf '%s\n' "${_dpf_values_src}" | awk '
            /^[[:space:]]*\[[^]]+\][[:space:]]*$/ { indpf = ($0 ~ /^[[:space:]]*\[dpf\][[:space:]]*$/) ? 1 : 0 }
            indpf==1 && /^[[:space:]]*enabled[[:space:]]*=/ {
                # Anchor to the FIRST "=" so a trailing comment (e.g. "# default=true")
                # is not misread as the value — matches setup.sh _dpf_site_enabled.
                v=$0; sub(/^[^=]*=[[:space:]]*/,"",v); sub(/[[:space:]].*/,"",v); print v; exit
            }')"
        if [[ "${_dpf_enabled_val}" != "true" ]]; then
            if [[ -n "${CORE_VALUES:-}" ]]; then
                ERRORS+=("${_CORE_VALUES_LABEL}: DPF is enabled (the default) but the site config has no '[dpf]' table with 'enabled = true' on its own line — add one (enabled = true, docker_image_pull_secret = \"nico-pull-secret\"; see docs/manuals/dpf.md §3.5), or pass --skip-dpf")
            else
                ERRORS+=("${_CORE_VALUES_LABEL}: the default [dpf] block (normally '#dpf# '-commented) is missing or malformed — restore helm-prereqs/values/nico-core.yaml, or pass --skip-dpf")
            fi
        fi
    fi
fi

# KMIP KEK provider client material. setup.sh loads these three files into
# Secret nico-system/nico-kmip-client before Phase 6; see README.md →
# "Opting in to the KMIP KEK provider". The mounts and the Secret itself are
# checked against the site config in 4c below.
if [[ -n "${NICO_KMIP_CLIENT_DIR:-}" ]]; then
    if [[ "${SKIP_CORE:-false}" == "true" ]]; then
        ERRORS+=("NICO_KMIP_CLIENT_DIR cannot be used with --skip-core — unset it or install NICo Core")
    elif [[ ! -d "${NICO_KMIP_CLIENT_DIR}" ]]; then
        ERRORS+=("NICO_KMIP_CLIENT_DIR='${NICO_KMIP_CLIENT_DIR}' is not a directory")
    else
        for _kmip_file in ca.pem client.pem client.key; do
            if [[ ! -s "${NICO_KMIP_CLIENT_DIR}/${_kmip_file}" || ! -r "${NICO_KMIP_CLIENT_DIR}/${_kmip_file}" ]]; then
                ERRORS+=("NICO_KMIP_CLIENT_DIR='${NICO_KMIP_CLIENT_DIR}' has no readable, non-empty ${_kmip_file}    (setup.sh loads ca.pem, client.pem, and client.key into Secret nico-system/nico-kmip-client)")
            fi
        done
    fi
fi

# ---------------------------------------------------------------------------
# 2. Required tools
# ---------------------------------------------------------------------------
for _tool in helm helmfile kubectl jq ssh-keygen envsubst; do
    command -v "${_tool}" &>/dev/null || \
        WARNINGS+=("'${_tool}' not found in PATH — install it before running setup.sh")
done

# ---------------------------------------------------------------------------
# 3. values/metallb-config.yaml — static checks (no cluster access needed)
# ---------------------------------------------------------------------------
_METALLB_CFG="${METALLB_CONFIG:-${SCRIPT_DIR}/values/metallb-config.yaml}"
_METALLB_CFG_LABEL="${METALLB_CONFIG:-values/metallb-config.yaml}"
_METALLB_RENDERED=""

if [[ ! -e "${_METALLB_CFG}" ]]; then
    ERRORS+=("${_METALLB_CFG_LABEL} not found — restore from git or pass --metallb-config")
else
    # Render once, then validate the same effective manifest that setup.sh applies.
    if command -v kubectl &>/dev/null; then
        if [[ -d "${_METALLB_CFG}" ]]; then
            _METALLB_RENDERED="$(kubectl kustomize "${_METALLB_CFG}" 2>/dev/null)" || \
                ERRORS+=("${_METALLB_CFG_LABEL}: kustomize render failed")
        else
            _METALLB_RENDERED="$(cat "${_METALLB_CFG}")"
        fi
        # YAML syntax — kubectl dry-run with validate=false, but filter out
        # API discovery errors. MetalLB CRDs may not be installed yet, and
        # cluster reachability is checked separately below.
        if [[ -n "${_METALLB_RENDERED}" ]]; then
            _yaml_out="$(printf '%s\n' "${_METALLB_RENDERED}" | \
                kubectl apply --dry-run=client --validate=false -f - 2>&1)" || true
            _yaml_real_errors="$(echo "${_yaml_out}" | \
                grep -Ei 'error:|unable to|invalid|yaml|json|cannot|could not|failed|no matches for kind|resource mapping not found|ensure CRDs are installed|couldn.t get current server API group list|The connection to the server|dial tcp|i/o timeout|context deadline exceeded|no route to host|network is unreachable|connect: connection refused' | \
                grep -vE 'no matches for kind|resource mapping not found|ensure CRDs are installed|couldn.t get current server API group list|unable to recognize .*: Get |The connection to the server|Unable to connect to the server|dial tcp|i/o timeout|context deadline exceeded|no route to host|network is unreachable|connect: connection refused' || true)"
            if [[ -n "${_yaml_real_errors}" ]]; then
                ERRORS+=("${_METALLB_CFG_LABEL}: YAML parse error — ${_yaml_real_errors}")
            fi
        fi
    elif [[ -f "${_METALLB_CFG}" ]]; then
        _METALLB_RENDERED="$(cat "${_METALLB_CFG}")"
    else
        WARNINGS+=("${_METALLB_CFG_LABEL}: cannot render kustomize directory because kubectl is not available")
    fi

    # At least one active IPAddressPool
    if [[ -n "${_METALLB_RENDERED}" ]] && \
       ! printf '%s\n' "${_METALLB_RENDERED}" | grep -qE '^kind: IPAddressPool'; then
        ERRORS+=("${_METALLB_CFG_LABEL}: no IPAddressPool defined")
    fi

    # Advertisement mode consistency
    _n_bgp_peer=$(printf '%s\n' "${_METALLB_RENDERED}" | grep -cE '^kind: BGPPeer' || true)
    _n_bgp_adv=$( printf '%s\n' "${_METALLB_RENDERED}" | grep -cE '^kind: BGPAdvertisement' || true)
    _n_l2_adv=$(  printf '%s\n' "${_METALLB_RENDERED}" | grep -cE '^kind: L2Advertisement' || true)

    if [[ -n "${_METALLB_RENDERED}" ]]; then
        if [[ "${_n_bgp_peer}" -gt 0 && "${_n_l2_adv}" -gt 0 ]]; then
            ERRORS+=("${_METALLB_CFG_LABEL}: BGPPeer and L2Advertisement are both active — choose one mode only")
        elif [[ "${_n_bgp_peer}" -eq 0 && "${_n_l2_adv}" -eq 0 ]]; then
            ERRORS+=("${_METALLB_CFG_LABEL}: no advertisement mode configured — add BGPPeer+BGPAdvertisement (BGP) or L2Advertisement (L2)")
        elif [[ "${_n_bgp_peer}" -gt 0 && "${_n_bgp_adv}" -eq 0 ]]; then
            ERRORS+=("${_METALLB_CFG_LABEL}: BGPPeer defined but no BGPAdvertisement — VIPs will not be announced")
        fi
    fi

    # BGP ASNs must be non-zero integers
    while IFS= read -r _line; do
        if [[ "${_line}" =~ ^[[:space:]]*(my|peer)ASN:[[:space:]]*([0-9]+) ]]; then
            [[ "${BASH_REMATCH[2]}" -eq 0 ]] && \
                ERRORS+=("${_METALLB_CFG_LABEL}: ASN value is 0 — set a valid BGP ASN")
        fi
    done < <(printf '%s\n' "${_METALLB_RENDERED}")
fi

# ---------------------------------------------------------------------------
# 3b. Site values completeness — every site-specific value must be populated.
#     Fails on leftover EXAMPLE/placeholder tokens in ACTIVE (non-comment) lines of
#     values.yaml + values/nico-core.yaml + values/metallb-config.yaml, and on a few
#     required keys. (Comment lines and inline `# …` comments are stripped first.)
# ---------------------------------------------------------------------------
_SITE_VALUES_CFG="${SCRIPT_DIR}/values.yaml"
_REST_VALUES_CFG="${SCRIPT_DIR}/values/nico-rest.yaml"
_PLACEHOLDER_RE='EXAMPLE|examplesite|example\.com|TMP_SITE|REPLACE_WITH|<your-registry>|<yoursite>|your-site|changeme|REPLACE_ME'
for _vf in "${_SITE_VALUES_CFG}" "${_CORE_VALUES_CFG}" "${_METALLB_CFG}"; do
    [[ -f "${_vf}" ]] || continue
    _hits="$(sed -E 's/[[:space:]]+#.*$//; /^[[:space:]]*#/d' "${_vf}" | grep -nEi "${_PLACEHOLDER_RE}" || true)"
    if [[ -n "${_hits}" ]]; then
        ERRORS+=("${_vf##*/}: unpopulated placeholder value(s) — every site value must be set:"$'\n'"$(printf '%s\n' "${_hits}" | sed 's/^/          /')")
    fi
done

# Empty-but-required site values — the committed templates ship BLANK (no site
# data). Every active (uncommented) required value must be filled before install.
# Comment lines + inline `# …` comments are stripped first.
_strip_comments() { sed -E 's/[[:space:]]+#.*$//; /^[[:space:]]*#/d' "$1"; }

# Reads a scalar field nested directly under a YAML key, at any indentation
# depth (top-level or nested, e.g. the `enabled` under `nico-rest-api.config.
# keycloak:`). Unlike `grep -A<n> key: | grep field:`, this isn't a
# fixed-line-count window — it scans until the next line at the same or
# shallower indentation as the matched key, so it doesn't silently break
# (falling through to a caller's default) when a comment block above the
# field grows. Shared with setup.sh, which sources this file, and
# reimplemented standalone in scripts/migrate-temporal-keycloak-db.sh.
_yaml_toplevel_value() {
    local _file="$1" _key="$2" _field="$3"
    awk -v key="${_key}" -v field="${_field}" '
        {
            indent = match($0, /[^ ]/) - 1
            trimmed = $0
            sub(/^[[:space:]]*/, "", trimmed)
        }
        !in_block && trimmed == key ":" { in_block = 1; key_indent = indent; next }
        in_block && trimmed != "" && trimmed !~ /^#/ && indent <= key_indent { exit }
        in_block && trimmed ~ "^" field ":[[:space:]]*" {
            sub("^" field ":[[:space:]]*", "", trimmed)
            sub(/[[:space:]]+#.*/, "", trimmed)
            gsub(/"/, "", trimmed)
            print trimmed
            exit
        }
    ' "${_file}"
}

# Prints the namespace Keycloak deploys into: KEYCLOAK_NS, else keycloak.namespace.
_keycloak_ns() {
    local _ns="${KEYCLOAK_NS:-$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" keycloak namespace)}"
    printf '%s\n' "${_ns:-nico-rest}"
}

# Sets the realm and the client that keycloak/setup.sh assigns client scopes in, from the
# nico-rest-api values file $1.
#
# keycloak/setup.sh works in the Keycloak it deploys. When keycloak.baseURL names that
# Keycloak's Service, the realm and the client are the ones nico-rest-api is configured
# with, which are not necessarily the names realm-configmap.yaml ships. The values file
# decides, not a KEYCLOAK_REALM left in the environment for get-token.sh, so that the
# installer and nico-rest-api agree. keycloak/setup.sh falls back to its defaults for a
# field the file leaves out. A file without baseURL is treated the same way.
#
# When keycloak.baseURL names another Keycloak, the realm in the values file is in that
# one, which this installer does not manage. keycloak/setup.sh then keeps its defaults,
# the realm realm-configmap.yaml imports.
#
# Renders $1 through helm + jq rather than _yaml_toplevel_value so YAML quotes decode the
# same way phase 7g's helm install decodes them, while invalid YAML fails before
# keycloak/setup.sh migrates the database.
_set_keycloak_scope_target() {
    local _values="$1" _chart _rendered _lines _url _realm _client _host _ns
    _chart="$(mktemp -d)"
    mkdir -p "${_chart}/templates"
    printf 'apiVersion: v2\nname: keycloak-values\nversion: 0.1.0\n' > "${_chart}/Chart.yaml"
    printf '{{ toJson .Values }}\n' > "${_chart}/templates/values.txt"
    _rendered="$(helm template keycloak-values "${_chart}" -f "${_values}")" || {
        rm -rf "${_chart}"
        return 1
    }
    rm -rf "${_chart}"
    _lines="$(jq -r '
        .["nico-rest-api"].config.keycloak
        | [(.baseURL // ""), (.realm // ""), (.clientID // "")]
        | if all(type == "string" and (contains("\n") | not)) then .[]
          else error("nico-rest-api.config.keycloak baseURL, realm and clientID must be strings") end
    ' <<< "${_rendered#*$'\n'# Source: *$'\n'}")" || return 1
    {
        IFS= read -r _url || true
        IFS= read -r _realm || true
        IFS= read -r _client || true
    } <<< "${_lines}"
    _host="${_url#*://}"
    _host="${_host%%/*}"
    _host="${_host%%:*}"
    _ns="$(_keycloak_ns)"
    case "${_host}" in
        ""|keycloak|"keycloak.${_ns}"|"keycloak.${_ns}.svc"|"keycloak.${_ns}.svc.cluster.local")
            KEYCLOAK_REALM="${_realm}"
            KEYCLOAK_REST_CLIENT_ID="${_client}"
            export KEYCLOAK_REALM KEYCLOAK_REST_CLIENT_ID
            ;;
        *)
            unset KEYCLOAK_REALM KEYCLOAK_REST_CLIENT_ID
            echo "  nico-rest-api is configured with the Keycloak at ${_url}, which this"
            echo "  installer does not deploy. Client scopes are assigned in the bundled realm"
            echo "  only. Assign the ones rest-api/auth/README.md lists in that Keycloak."
            ;;
    esac
}

# Prints the PostgreSQL host the deployed Temporal or Keycloak connects to, or
# nothing when it isn't deployed. Fails when the cluster can't be read, when
# Temporal's services don't all name the same host, or when a deployed Keycloak
# doesn't set KC_DB_URL as a literal value.
#
# Temporal's host comes from the ConfigMaps its pods load, not Helm's values.
# Helm reports the latest revision even when its pre-upgrade schema hook failed
# before the ConfigMaps changed, so it can name a database Temporal never used.
_deployed_db_host() {
    local _service _config _configs="" _found=0 _hosts _kc_ns _kc_deployment _kc_url
    case "$1" in
        temporal)
            for _service in frontend history matching worker; do
                _config="$(kubectl get configmap "temporal-${_service}-config" -n temporal \
                    --ignore-not-found -o jsonpath='{.data.config_template\.yaml}')" || return 1
                if [[ -n "${_config}" ]]; then
                    _found=$((_found + 1))
                    _configs+="${_config}"$'\n'
                fi
            done
            [[ "${_found}" -gt 0 ]] || return 0
            [[ "${_found}" -eq 4 ]] || return 1
            _hosts="$(awk '$1 == "connectAddr:" { v = $2; gsub(/"/, "", v); sub(/:[0-9]+$/, "", v); print v }' \
                <<< "${_configs}" | sort -u)"
            [[ -n "${_hosts}" && "${_hosts}" != *$'\n'* ]] || return 1
            printf '%s\n' "${_hosts}"
            ;;
        keycloak)
            _kc_ns="$(_keycloak_ns)"
            _kc_deployment="$(kubectl get deployment keycloak -n "${_kc_ns}" --ignore-not-found -o name)" \
                || return 1
            [[ -n "${_kc_deployment}" ]] || return 0
            _kc_url="$(kubectl get deployment keycloak -n "${_kc_ns}" \
                -o jsonpath='{.spec.template.spec.containers[?(@.name=="keycloak")].env[?(@.name=="KC_DB_URL")].value}')" \
                || return 1
            [[ -n "${_kc_url}" ]] || return 1
            _kc_url="${_kc_url#jdbc:postgresql://}"
            printf '%s\n' "${_kc_url%%[:/]*}"
            ;;
    esac
}

# setup.sh records each workload's database location here after deploying it,
# and migrate-temporal-keycloak-db.sh leaves its receipt here. It lives with the
# databases, so deleting the postgres namespace removes it too.
_DB_RECORD_CONFIGMAP="nico-workload-databases"

# Sets _DB_LOCATION to where the component's database is now: nico-pg-cluster,
# standalone, new, or other. The deployed workload decides first, then the
# location setup.sh recorded, then, for Temporal only, whether the standalone
# StatefulSet or its volume is still there. Phase 7c reattaches a retained
# volume. Sets
# _DB_LOCATION_ERROR for other, and leaves _DB_LOCATION empty with an error
# when the cluster can't be read.
_db_location() {
    local _component="$1" _db_host _recorded _standalone
    _DB_LOCATION=""
    _DB_LOCATION_ERROR=""
    if ! _db_host="$(_deployed_db_host "${_component}" 2>/dev/null)" \
        || ! _recorded="$(kubectl get configmap "${_DB_RECORD_CONFIGMAP}" -n postgres \
            --ignore-not-found -o jsonpath="{.data.${_component}}" 2>/dev/null)" \
        || ! _standalone="$(kubectl get statefulset/postgres \
            persistentvolumeclaim/postgres-data-postgres-0 -n postgres \
            --ignore-not-found -o name 2>/dev/null)"; then
        _DB_LOCATION_ERROR="could not tell which PostgreSQL the deployed ${_component} uses"
        return 0
    fi
    # Only the names Kubernetes DNS resolves for the two Services count. A host
    # with any other suffix, such as .example.net, is a different database.
    case "${_db_host}" in
        nico-pg-cluster.postgres | nico-pg-cluster.postgres.svc \
            | nico-pg-cluster.postgres.svc.cluster.local | nico-pg-cluster.postgres.svc.cluster.local.)
            _DB_LOCATION=nico-pg-cluster
            return 0
            ;;
        postgres.postgres | postgres.postgres.svc \
            | postgres.postgres.svc.cluster.local | postgres.postgres.svc.cluster.local.)
            _DB_LOCATION=standalone
            return 0
            ;;
        ?*)
            _DB_LOCATION=other
            _DB_LOCATION_ERROR="doesn't recognize ${_db_host}, the PostgreSQL host the deployed ${_component} uses"
            return 0
            ;;
    esac
    case "${_recorded}" in
        nico-pg-cluster)
            _DB_LOCATION=nico-pg-cluster
            ;;
        standalone)
            # Without the StatefulSet or its volume, the data the record points
            # at is gone, so the database starts fresh like a new one.
            if [[ -n "${_standalone}" ]]; then
                _DB_LOCATION=standalone
            else
                _DB_LOCATION=new
            fi
            ;;
        "")
            # REST always deploys Temporal, so a missing release next to the
            # StatefulSet means it was deleted. Keycloak is optional, so a
            # missing Deployment usually means it was never deployed.
            if [[ "${_component}" == "temporal" && -n "${_standalone}" ]]; then
                _DB_LOCATION=standalone
            else
                _DB_LOCATION=new
            fi
            ;;
        *)
            _DB_LOCATION=other
            _DB_LOCATION_ERROR="doesn't recognize ${_recorded}, the location recorded for ${_component} in the ${_DB_RECORD_CONFIGMAP} ConfigMap"
            ;;
    esac
    return 0
}

# Resolves temporal.useHaPostgres or keycloak.useHaPostgres into
# _USE_HA_POSTGRES as true or false. `auto` keeps the database where
# _db_location finds it, so it never moves an existing database, and a new Site
# gets nico-pg-cluster. With postgresql.enabled false, nico-pg-cluster is an
# external or out-of-band PostgreSQL, which only exists once the Site
# provisions it, so a new Site's `auto` means false. Records a blocking error and leaves
# _USE_HA_POSTGRES empty when it can't decide, since phase 7 can't run then.
#
# A Keycloak that nico-rest.yaml disables resolves to true without looking at
# the cluster. Phase 7d won't deploy it, so it needs no database, and a
# Deployment the Site runs itself under that name must not block setup.
_resolve_use_ha_postgres() {
    local _component="$1" _value
    _USE_HA_POSTGRES=""
    if [[ "${_component}" == "keycloak" \
        && "$(_yaml_toplevel_value "${_REST_VALUES_CFG}" keycloak enabled)" != "true" ]]; then
        _USE_HA_POSTGRES=true
        return 0
    fi
    _value="$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" "${_component}" useHaPostgres)"
    case "${_value}" in
        true | false)
            _USE_HA_POSTGRES="${_value}"
            return 0
            ;;
        auto) ;;
        *)
            # _check_use_ha_postgres_value already recorded the error.
            return 0
            ;;
    esac

    _db_location "${_component}"
    case "${_DB_LOCATION}" in
        nico-pg-cluster)
            _USE_HA_POSTGRES=true
            ;;
        new)
            if [[ "$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" postgresql enabled)" == "false" ]]; then
                _USE_HA_POSTGRES=false
            else
                _USE_HA_POSTGRES=true
            fi
            ;;
        standalone)
            _USE_HA_POSTGRES=false
            ;;
        other)
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: auto ${_DB_LOCATION_ERROR}. setup.sh only runs ${_component} on nico-pg-cluster or the standalone postgres.postgres StatefulSet")
            ;;
        *)
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: auto ${_DB_LOCATION_ERROR}. Check cluster access and re-run")
            ;;
    esac
    return 0
}

# Records a blocking error unless the resolved value (true or false) can
# safely keep or move the component's database. Moving it off the standalone
# StatefulSet onto nico-pg-cluster needs the receipt
# migrate-temporal-keycloak-db.sh leaves after a complete copy. Every Deployment
# it stopped also has to keep the uid and generation the receipt lists. A
# restart, scale, or recreate changes them, and may have let the standalone
# database take writes the copy doesn't have. A move back off nico-pg-cluster
# has no supported reverse migration, and a workload on any other host would be
# repointed without its data, so both stop setup too.
_check_db_cutover() {
    local _component="$1" _target="$2" _ns _receipt _state _recorded _entry _dep _hint
    local -a _deployments _entries
    _hint="helm-prereqs/scripts/migrate-temporal-keycloak-db.sh --db ${_component}"
    _db_location "${_component}"
    case "${_DB_LOCATION}" in
        standalone)
            if [[ "${_target}" != "true" ]]; then
                return 0
            fi
            ;;
        nico-pg-cluster)
            if [[ "${_target}" == "false" ]]; then
                BLOCKING_ERRORS+=("${_component}.useHaPostgres: false would move ${_component} off nico-pg-cluster onto the standalone postgres.postgres StatefulSet, which has no supported reverse migration. Set it to auto or true")
            fi
            return 0
            ;;
        other)
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: preflight ${_DB_LOCATION_ERROR}. setup.sh only runs ${_component} on nico-pg-cluster or the standalone postgres.postgres StatefulSet, so either value would repoint it without its data")
            return 0
            ;;
        "")
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: preflight ${_DB_LOCATION_ERROR}, so it can't rule out moving ${_component} between the standalone postgres.postgres StatefulSet and nico-pg-cluster. Check cluster access and re-run")
            return 0
            ;;
        *) return 0 ;;
    esac

    case "${_component}" in
        temporal)
            _ns=temporal
            _deployments=(temporal-frontend temporal-history temporal-matching temporal-worker)
            ;;
        keycloak)
            _ns="$(_keycloak_ns)"
            _deployments=(keycloak)
            ;;
    esac
    if ! _receipt="$(kubectl get configmap "${_DB_RECORD_CONFIGMAP}" -n postgres \
        --ignore-not-found -o jsonpath="{.data.${_component}-migrated}" 2>/dev/null)"; then
        BLOCKING_ERRORS+=("${_component}.useHaPostgres: preflight could not read the migration receipt in the ${_DB_RECORD_CONFIGMAP} ConfigMap. Check cluster access and re-run")
        return 0
    fi
    if [[ -z "${_receipt}" ]]; then
        if [[ "$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" postgresql enabled)" == "false" ]]; then
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: true moves ${_component} off the standalone postgres.postgres StatefulSet, but its data hasn't been migrated, and 2.4 doesn't support copying it into an external or out-of-band PostgreSQL. Set it to auto. Support is tracked in https://github.com/dsx-ai-factory/infra-controller/issues/7989")
        else
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: true moves ${_component} off the standalone postgres.postgres StatefulSet, but its data hasn't been migrated. Run '${_hint}' first")
        fi
        return 0
    fi
    read -r -a _entries <<< "${_receipt}"
    for _dep in "${_deployments[@]}"; do
        if ! _state="$(kubectl get deployment "${_dep}" -n "${_ns}" --ignore-not-found \
            -o jsonpath='{.metadata.uid}/{.metadata.generation}' 2>/dev/null)"; then
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: preflight could not read ${_ns}/${_dep}. Check cluster access and re-run")
            return 0
        fi
        _recorded=""
        for _entry in "${_entries[@]}"; do
            if [[ "${_entry%%=*}" == "${_dep}" ]]; then
                _recorded="${_entry#*=}"
            fi
        done
        if [[ -z "${_state}" || "${_state}" != "${_recorded}" ]]; then
            BLOCKING_ERRORS+=("${_component}.useHaPostgres: ${_ns}/${_dep} changed after the migration, so the standalone database may have newer data. Run '${_hint}' again")
            return 0
        fi
    done
    return 0
}

# Succeeds when the value can move the component's database, which only an
# explicit true or false can. auto follows wherever the database already is.
_can_move_db() {
    [[ "$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" "$1" useHaPostgres)" != "auto" ]]
}

# Records a blocking error when KEYCLOAK_NS differs from keycloak.namespace.
# ESO syncs Keycloak's nico-pg-cluster credentials only into keycloak.namespace,
# so phase 7d would wait for them in the wrong namespace until it times out.
_check_keycloak_ns() {
    local _values_ns
    _values_ns="$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" keycloak namespace)"
    _values_ns="${_values_ns:-nico-rest}"
    if [[ -n "${KEYCLOAK_NS:-}" && "${KEYCLOAK_NS}" != "${_values_ns}" ]]; then
        BLOCKING_ERRORS+=("KEYCLOAK_NS is ${KEYCLOAK_NS}, but keycloak.namespace is ${_values_ns}. ESO only syncs Keycloak's database credentials into keycloak.namespace, so set keycloak.namespace instead, or unset KEYCLOAK_NS")
    fi
    return 0
}

# Records a blocking error for a useHaPostgres value other than true, false, or
# auto. The nico-prereqs chart fails to render one in phases 2 and 5, which run
# on --skip-rest too, so this check stays outside section 8.
_check_use_ha_postgres_value() {
    local _value
    _value="$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" "$1" useHaPostgres)"
    case "${_value}" in
        true | false | auto) ;;
        *) BLOCKING_ERRORS+=("values.yaml: $1.useHaPostgres must be true, false, or auto (got '${_value}')") ;;
    esac
    return 0
}
_check_use_ha_postgres_value temporal
_check_use_ha_postgres_value keycloak

if [[ "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
    # nico-api.hostname must be a real external hostname
    if _strip_comments "${_CORE_VALUES_CFG}" | grep -qE '^[[:space:]]*hostname:[[:space:]]*("")?[[:space:]]*$'; then
        ERRORS+=("${_CORE_VALUES_LABEL}: nico-api.hostname is empty — set your external nico-api hostname")
    fi
    # Parse YAML so formatting cannot bypass active-Service checks; parser failures are errors.
    if ! command -v python3 &>/dev/null; then
        ERRORS+=("Core VIP preflight requires python3 with PyYAML — install them before running setup.sh")
    elif _vip_checks="$(python3 "${SCRIPT_DIR}/check-external-service-vips.py" "${_CORE_VALUES_CFG}" --metallb-stdin <<< "${_METALLB_RENDERED}" 2>&1)"; then
        # Duplicate VIPs remain warnings; missing, malformed, or out-of-pool VIPs are errors.
        # Route pool errors to their own input file.
        while IFS= read -r _check; do
            case "${_check}" in
                "ERROR[pool]: "*) ERRORS+=("${_METALLB_CFG_LABEL}: ${_check#ERROR\[pool\]: }") ;;
                "ERROR: "*) ERRORS+=("${_CORE_VALUES_LABEL}: ${_check#ERROR: }") ;;
                "WARNING: "*) WARNINGS+=("${_CORE_VALUES_LABEL}: ${_check#WARNING: }") ;;
            esac
        done <<< "${_vip_checks}"
    else
        ERRORS+=("${_CORE_VALUES_LABEL}: ${_vip_checks}")
    fi
fi

# ---------------------------------------------------------------------------
# 3c. Validate Core values for --skip-dpf before the deployment phases.
# The renderer checks the same YAML, TOML, and parser dependencies used in phase 6.
# ---------------------------------------------------------------------------
_check_skip_dpf_core_values() {
    local _skip_dpf_checks
    if ! _skip_dpf_checks="$(python3 "${SCRIPT_DIR}/render-skip-dpf-values.py" "${_CORE_VALUES_CFG}" /dev/null 2>&1)"; then
        BLOCKING_ERRORS+=("${_CORE_VALUES_LABEL}: ${_skip_dpf_checks}")
    fi
}
if [[ "${INSTALL_DPF:-true}" == "false" && "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
    _check_skip_dpf_core_values
fi

# ---------------------------------------------------------------------------
# 3d. --skip-vault: nothing in the Core values may make nico-api build a Vault
#     client. setup.sh sets global.certificate.issuerRef (site-issuer, kind
#     ClusterIssuer, group cert-manager.io), both cert-manager flags, and
#     nico-api.vault.enabled=false; the checker
#     covers what those --set values do not reach: the site TOML's [secrets]
#     section (absent means the Vault credential store), Transit KMS
#     providers, [certificates] flags set to false in the site TOML, issuer
#     references to vault-nico-issuer below the top level, and
#     nico-api.vaultClusterInfo. It needs python3 with PyYAML and a TOML
#     parser (3.11 tomllib or the tomli package): the [secrets] section must
#     be read, so a missing parser is an error here, not a warning.
#     Findings block setup even with --ignore-preflight-errors: continuing would drop the Vault
#     ConfigMap and Secrets from nico-prereqs in phase 5 and crash-loop
#     nico-api until the phase 6 --wait times out, taking an existing
#     Vault site down.
# ---------------------------------------------------------------------------
_check_vault_free_core_values() {
    local _vault_free_checks _check
    if ! command -v python3 &>/dev/null; then
        BLOCKING_ERRORS+=("--skip-vault preflight requires python3 with PyYAML and a TOML parser (python3 3.11 or the tomli package) to check ${_CORE_VALUES_LABEL} — install them before running setup.sh")
        return 0
    fi
    if _vault_free_checks="$(python3 "${SCRIPT_DIR}/check-vault-free.py" "${_CORE_VALUES_CFG}" 2>&1)"; then
        while IFS= read -r _check; do
            case "${_check}" in
                "ERROR: "*) BLOCKING_ERRORS+=("${_CORE_VALUES_LABEL}: ${_check#ERROR: }") ;;
                "WARNING: "*) WARNINGS+=("${_CORE_VALUES_LABEL}: ${_check#WARNING: }") ;;
            esac
        done <<< "${_vault_free_checks}"
    else
        BLOCKING_ERRORS+=("${_CORE_VALUES_LABEL}: ${_vault_free_checks}")
    fi
    return 0
}
if [[ "${INSTALL_VAULT:-true}" == "false" && "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
    _check_vault_free_core_values
fi

# Prints the legacy PSM/NSM hook resources that cleanup-legacy-flow-managers.sh
# removes, one per line, probing the same resource names and namespaces as that
# script. Returns 1 when a probe failed, so the caller can tell "none" from
# "unknown"; the names found by the other probes are still printed.
_legacy_flow_manager_markers() {
    local _rc=0 _found
    _found="$(kubectl get job/flow-vault-tokens serviceaccount/flow-vault-tokens-sa \
        -n "${NICO_SYSTEM_NS:-nico-system}" --ignore-not-found -o name 2>/dev/null)" || _rc=1
    printf '%s\n' "${_found}"
    _found="$(kubectl get secret/psm-vault-token secret/nsm-vault-token \
        -n "${NICO_FLOW_NAMESPACE:-flow}" --ignore-not-found -o name 2>/dev/null)" || _rc=1
    printf '%s\n' "${_found}"
    _found="$(kubectl get clusterrole/flow-vault-tokens-writer \
        clusterrolebinding/flow-vault-tokens-writer --ignore-not-found -o name 2>/dev/null)" || _rc=1
    printf '%s\n' "${_found}"
    return "${_rc}"
}

# --skip-vault with legacy PSM/NSM hook resources: their cleanup
# (cleanup-legacy-flow-managers.sh, after the Core phase) revokes Vault tokens
# through vaultroottoken and vault-0, so it needs Vault. Report the markers
# here, before any mutation, instead of stopping setup after phase 6; the
# cleanup script keeps its own guard as the backstop. Needs the cluster.
# Blocking: --ignore-preflight-errors cannot skip it, because the run would mutate the cluster
# and then stop on the same markers after the Core phase.
_check_skip_vault_legacy_flow_managers() {
    local _markers _rc=0
    [[ "${INSTALL_VAULT:-true}" == "false" ]] || return 0
    _markers="$(_legacy_flow_manager_markers)" || _rc=$?
    _markers="$(printf '%s\n' "${_markers}" | sed '/^$/d' | paste -sd ' ' -)"
    if [[ -n "${_markers}" ]]; then
        BLOCKING_ERRORS+=("--skip-vault: legacy PSM/NSM hook resources exist (${_markers}) and their cleanup revokes Vault tokens, so it needs Vault — run setup.sh once with Vault installed before using --skip-vault (see helm-prereqs/README.md, section \"Installing without Vault\")")
    elif (( _rc != 0 )); then
        WARNINGS+=("--skip-vault: could not inspect the legacy PSM/NSM hook resources (job/flow-vault-tokens, secret/psm-vault-token, clusterrole/flow-vault-tokens-writer and their companions); if they exist, cleanup-legacy-flow-managers.sh stops setup after the Core phase because their cleanup needs Vault")
    fi
    return 0
}

# Prints every Vault consumer in the cluster, one per line:
#   deployment/<namespace>/<name> (<references>)        a Deployment in the NICo
#       namespace that references Vault, by VAULT_ADDR or by the nico-prereqs
#       Vault Secrets and ConfigMap (_vault_deployment_references in
#       vault-consumers.sh, which health-check.sh uses too; no Deployment name
#       is assumed)
#   certificate/<namespace>/<name> (vault-nico-issuer)  a cert-manager Certificate
#       issued by the Vault PKI ClusterIssuer, which renews through the
#       cert-manager Vault-auth ServiceAccount and token
# Returns 1 when a probe failed (the error goes to stderr), so callers never
# read a failure as "no consumers". A cluster without the cert-manager CRDs has no
# Certificates. Used by setup.sh (phase 5 and the end of the run) and preflight 4f;
# health-check.sh mirrors the Certificate probe.
_vault_consumers() {
    local _rc=0 _out _name _references _ref _issuer _errfile
    local _ns="${NICO_SYSTEM_NS:-nico-system}"
    if _out="$(_vault_deployment_references "${_ns}")"; then
        while read -r _name _references; do
            if [[ -n "${_name}" && -n "${_references}" ]]; then
                printf 'deployment/%s/%s (%s)\n' "${_ns}" "${_name}" "${_references}"
            fi
        done <<< "${_out}"
    else
        _rc=1
    fi
    _errfile="$(mktemp)"
    if _out="$(kubectl get certificates.cert-manager.io -A \
            -o jsonpath='{range .items[*]}{.metadata.namespace}{"/"}{.metadata.name}{" "}{.spec.issuerRef.name}{"\n"}{end}' 2>"${_errfile}")"; then
        while read -r _ref _issuer; do
            if [[ -n "${_ref}" && "${_issuer}" == "vault-nico-issuer" ]]; then
                printf 'certificate/%s (vault-nico-issuer)\n' "${_ref}"
            fi
        done <<< "${_out}"
    elif grep -qE "doesn't have a resource type|no matches for kind|could not find the requested resource" "${_errfile}"; then
        : # cert-manager is not installed, so there are no Certificates
    else
        cat "${_errfile}" >&2
        _rc=1
    fi
    rm -f "${_errfile}"
    return "${_rc}"
}

# --skip-vault consumers that this run does not redeploy: Core (--skip-core),
# Flow and the site-agent (--skip-rest), RMS (--skip-rms), or any Certificate
# outside those releases. setup.sh keeps the Vault resources in nico-prereqs
# until none of them references Vault, so the run changes less than the flags
# suggest. A warning, not an error: the run is safe. Needs the cluster.
_check_skip_vault_consumers_not_redeployed() {
    local _consumers _consumer _kept=""
    local _core_ns="${NICO_SYSTEM_NS:-nico-system}" _flow_ns="${NICO_FLOW_NAMESPACE:-flow}" _rms_ns="${_RMS_NS:-rack-manager}"
    [[ "${INSTALL_VAULT:-true}" == "false" ]] || return 0
    if ! _consumers="$(_vault_consumers)"; then
        WARNINGS+=("--skip-vault: could not inspect the Vault consumers (Deployments in ${_core_ns} and cert-manager Certificates); setup.sh stops before phase 5 while that query fails, because it keeps the Vault resources in nico-prereqs for any consumer that still references Vault")
        return 0
    fi
    while IFS= read -r _consumer; do
        [[ -n "${_consumer}" ]] || continue
        case "${_consumer}" in
            "deployment/${_core_ns}/"*|"certificate/${_core_ns}/"*)
                if [[ "${SKIP_CORE:-false}" != "true" ]]; then continue; fi ;;
            "certificate/${_flow_ns}/"*|"certificate/nico-rest/"*)
                if [[ "${SKIP_REST:-false}" != "true" ]]; then continue; fi ;;
            "certificate/${_rms_ns}/"*)
                if [[ "${INSTALL_RMS:-true}" == "true" ]]; then continue; fi ;;
        esac
        _kept="${_kept}${_kept:+, }${_consumer}"
    done <<< "${_consumers}"
    if [[ -n "${_kept}" ]]; then
        WARNINGS+=("--skip-vault: these still reference Vault and this run does not redeploy them: ${_kept}; the Vault resources stay in nico-prereqs until they are migrated (redeployed without Vault, or their Certificates reissued from site-issuer)")
    fi
    return 0
}

# Keep the prerequisite-only empty-pool check independent of Python when Core is skipped.
# Core installs validate both address families from parsed pools above.
if [[ "${SKIP_CORE:-false}" == "true" && -f "${_METALLB_CFG}" && ! -d "${_METALLB_CFG}" ]]; then
    if _strip_comments "${_METALLB_CFG}" | grep -qE '^kind:[[:space:]]*IPAddressPool' && \
       ! _strip_comments "${_METALLB_CFG}" | grep -qE '^[[:space:]]*-[[:space:]]*["'\'']?([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+|[0-9A-Fa-f]*:)'; then
        ERRORS+=("${_METALLB_CFG_LABEL}: IPAddressPool has no addresses — add your VIP CIDR(s)/range(s)")
    fi
fi

# siteName must be set and not the TMP_SITE default
if [[ -f "${_SITE_VALUES_CFG}" ]]; then
    _sn="$(grep -E '^siteName:' "${_SITE_VALUES_CFG}" | head -1 | sed -E 's/^siteName:[[:space:]]*//; s/["'\'' ]//g')"
    [[ -z "${_sn}" || "${_sn}" == "TMP_SITE" ]] && \
        ERRORS+=("values.yaml: siteName is not set (still '${_sn:-<empty>}')")
fi

# ---------------------------------------------------------------------------
# 3d. IPv4-only DPF VIP and Kea DHCP hook IP validation.
#     External Service VIPs and MetalLB pool syntax are checked above for both families.
# ---------------------------------------------------------------------------
_ip2int() { local a b c d; IFS=. read -r a b c d <<<"$1"; echo $(( (a<<24)+(b<<16)+(c<<8)+d )); }
_is_ipv4() {
    local ip="$1" a b c d
    [[ "$ip" =~ ^([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})$ ]] || return 1
    a=${BASH_REMATCH[1]}; b=${BASH_REMATCH[2]}; c=${BASH_REMATCH[3]}; d=${BASH_REMATCH[4]}
    (( a<=255 && b<=255 && c<=255 && d<=255 ))
}
# Does $1 (ip) fall within $2 (CIDR "a.b.c.d/n" or range "a.b.c.d-a.b.c.d")?
_ip_in_block() {
    local ip="$1" block="$2" ipi neti maskbits m start end
    ipi=$(_ip2int "$ip")
    if [[ "$block" == */* ]]; then
        neti=$(_ip2int "${block%/*}"); maskbits="${block#*/}"
        [[ "$maskbits" =~ ^[0-9]+$ ]] || return 2
        m=$(( 0xffffffff ^ ((1 << (32 - maskbits)) - 1) ))
        (( (ipi & m) == (neti & m) ))
    elif [[ "$block" == *-* ]]; then
        start=$(_ip2int "${block%-*}"); end=$(_ip2int "${block#*-}")
        (( ipi >= start && ipi <= end ))
    else
        return 2
    fi
}

# DPF DPU-cluster keepalived VIP must be a valid IPv4. It is NOT a MetalLB pool
# VIP (keepalived advertises it on the control-plane interface), so it is only
# format-checked here — consistent with how every other VIP is validated. The
# empty case is already an error above (near the DPF required-var block).
if [[ "${INSTALL_DPF:-true}" == "true" && -z "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG:-}" \
      && -n "${NICO_DPF_DPU_CLUSTER_VIP:-}" ]] \
   && ! _is_ipv4 "${NICO_DPF_DPU_CLUSTER_VIP}"; then
    ERRORS+=("NICO_DPF_DPU_CLUSTER_VIP='${NICO_DPF_DPU_CLUSTER_VIP}' is not a valid IPv4 address")
fi

if [[ "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
    # Collect the MetalLB pool blocks (CIDRs + ranges) from the rendered config.
    _POOL_BLOCKS=()
    if [[ -n "${_METALLB_RENDERED}" ]]; then
        while IFS= read -r _blk; do
            [[ -n "${_blk}" ]] && _POOL_BLOCKS+=("${_blk}")
        done < <(printf '%s\n' "${_METALLB_RENDERED}" | sed -E 's/[[:space:]]+#.*$//; /^[[:space:]]*#/d' \
                  | grep -oE '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+(/[0-9]+|-[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+)?' \
                  | grep -E '/[0-9]+$|-' )
    fi

    # kea DHCP hook IPs (nameservers / ntpServer / provisioningServer) are handed
    # to DPUs at boot — validate format + pool-containment (no dup check: these
    # intentionally mirror the unbound/ntp/pxe VIPs above).
    while IFS= read -r _kip; do
        [[ -z "${_kip}" ]] && continue
        if ! _is_ipv4 "${_kip}"; then
            ERRORS+=("${_CORE_VALUES_LABEL}: kea hookParameters IP '${_kip}' is not a valid IPv4 address")
        elif [[ ${#_POOL_BLOCKS[@]} -gt 0 ]]; then
            _in_pool=false
            for _blk in "${_POOL_BLOCKS[@]}"; do
                if _ip_in_block "${_kip}" "${_blk}"; then _in_pool=true; break; fi
            done
            ${_in_pool} || \
                WARNINGS+=("${_CORE_VALUES_LABEL}: kea hookParameters IP ${_kip} is not within any MetalLB pool — DPUs will be told to use an unreachable DNS/NTP/PXE endpoint")
        fi
    done < <(sed -E 's/[[:space:]]+#.*$//; /^[[:space:]]*#/d' "${_CORE_VALUES_CFG}" \
              | grep -E 'nameservers:|ntpServer:|provisioningServer:' | grep -oE '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+' )

fi

# nico-core: bootArtifactContainers must be populated or DPU/host HTTP boot 404s
if [[ -f "${_CORE_VALUES_CFG}" ]]; then
    if ! sed -E '/^[[:space:]]*#/d' "${_CORE_VALUES_CFG}" | grep -qE 'image:[[:space:]]*\S+.*boot-artifacts|boot-artifacts-'; then
        WARNINGS+=("${_CORE_VALUES_LABEL}: bootArtifactContainers appears empty — DPU/host HTTP boot will 404 (set nico-pxe.bootArtifactContainers)")
    fi
    # If unbound is enabled, it must have localData and an external VIP for DPUs to resolve .forge
    if sed -E '/^[[:space:]]*#/d' "${_CORE_VALUES_CFG}" | grep -qE '^[[:space:]]*enabled:[[:space:]]*true' && \
       sed -E '/^[[:space:]]*#/d' "${_CORE_VALUES_CFG}" | grep -qE '^unbound:'; then
        sed -E '/^[[:space:]]*#/d' "${_CORE_VALUES_CFG}" | grep -qE 'localData:' || \
            WARNINGS+=("${_CORE_VALUES_LABEL}: unbound enabled but no localData (.forge records) set")
    fi
fi

# ---------------------------------------------------------------------------
# 4–7. Cluster checks — all gated on kubectl being available and reachable
# ---------------------------------------------------------------------------
_CLUSTER_REACHABLE=false

if command -v kubectl &>/dev/null; then
    if ! kubectl cluster-info >/dev/null 2>&1; then
        ERRORS+=("Cannot reach the Kubernetes cluster — check KUBECONFIG and cluster connectivity")
    else
        _CLUSTER_REACHABLE=true
    fi
fi

if [[ "${_CLUSTER_REACHABLE}" == "true" ]]; then

    # -----------------------------------------------------------------------
    # 4b. Core image pull secrets — if setup.sh will not create them from
    #     REGISTRY_PULL_SECRET, verify referenced secrets already exist.
    # -----------------------------------------------------------------------
    if [[ "${SKIP_CORE:-false}" != "true" ]]; then
        if [[ -z "${_CORE_IMAGE_PULL_SECRETS}" ]]; then
            if [[ -z "${REGISTRY_PULL_SECRET:-}" ]]; then
                WARNINGS+=("${_CORE_VALUES_LABEL}: no imagePullSecrets found; image pulls must be public or preloaded on every node")
            fi
        else
            _existing_core_pull_secrets=0
            _planned_core_pull_secrets=0
            _missing_core_pull_secrets=""
            for _pull_secret in ${_CORE_IMAGE_PULL_SECRETS}; do
                if kubectl get secret "${_pull_secret}" -n nico-system >/dev/null 2>&1; then
                    _existing_core_pull_secrets=$(( _existing_core_pull_secrets + 1 ))
                elif [[ -n "${REGISTRY_PULL_SECRET:-}" && \
                        ( "${_pull_secret}" == "imagepullsecret" || \
                          "${_pull_secret}" == "nvcr-nico-dev" ) ]]; then
                    _planned_core_pull_secrets=$(( _planned_core_pull_secrets + 1 ))
                else
                    _missing_core_pull_secrets="${_missing_core_pull_secrets}${_missing_core_pull_secrets:+, }${_pull_secret}"
                fi
            done

            if [[ $(( _existing_core_pull_secrets + _planned_core_pull_secrets )) -eq 0 ]]; then
                _core_pull_secret_list="$(printf '%s\n' "${_CORE_IMAGE_PULL_SECRETS}" | tr '\n' ' ' | sed 's/[[:space:]]*$//')"
                if [[ -z "${REGISTRY_PULL_SECRET:-}" ]]; then
                    ERRORS+=("REGISTRY_PULL_SECRET is not set and ${_CORE_VALUES_LABEL} references imagePullSecrets (${_core_pull_secret_list}), but none exist in nico-system — set REGISTRY_PULL_SECRET, pre-create the pull secret(s), or remove imagePullSecrets for an unauthenticated registry")
                else
                    ERRORS+=("${_CORE_VALUES_LABEL} references imagePullSecrets (${_core_pull_secret_list}), but none exist in nico-system and setup.sh will not create those names")
                fi
            elif [[ -n "${_missing_core_pull_secrets}" ]]; then
                WARNINGS+=("${_CORE_VALUES_LABEL}: imagePullSecrets not found in nico-system: ${_missing_core_pull_secrets}")
            fi
        fi
    fi

    # -----------------------------------------------------------------------
    # 4c. KMIP KEK provider — when the site TOML declares a type = "kmip"
    #     provider, its ca_bundle, client_cert and client_key paths must lie
    #     under a nico-api.extraVolumeMounts mount, and the Secret behind that
    #     mount must exist in nico-system with the keys those paths read,
    #     unless setup.sh creates nico-kmip-client from NICO_KMIP_CLIENT_DIR
    #     this run, in which case an existing Secret must carry setup's label.
    #     Otherwise the mistake surfaces only inside the install, as a Pod
    #     stuck on a missing Secret or nico-api refusing to start on a
    #     missing file. The checker decides from the decoded values, so YAML
    #     quoting cannot hide a provider; it needs the TOML parser (python3
    #     3.11 or the tomli package) only when the site config mentions KMIP.
    # -----------------------------------------------------------------------
    if [[ "${SKIP_CORE:-false}" != "true" && -f "${_CORE_VALUES_CFG}" ]]; then
        _kmip_check_args=("${_CORE_VALUES_CFG}")
        if [[ -n "${NICO_KMIP_CLIENT_DIR:-}" ]]; then
            _kmip_check_args+=(--managed-secret)
        fi
        if ! command -v python3 &>/dev/null; then
            ERRORS+=("KMIP provider preflight requires python3 with PyYAML — install them before running setup.sh")
        elif _kmip_checks="$(python3 "${SCRIPT_DIR}/check-kmip-provider.py" "${_kmip_check_args[@]}" 2>&1)"; then
            while IFS= read -r _check; do
                case "${_check}" in
                    "ERROR: "*) ERRORS+=("${_CORE_VALUES_LABEL}: ${_check#ERROR: }") ;;
                    "WARNING: "*) WARNINGS+=("${_CORE_VALUES_LABEL}: ${_check#WARNING: }") ;;
                esac
            done <<< "${_kmip_checks}"
        else
            ERRORS+=("${_CORE_VALUES_LABEL}: ${_kmip_checks}")
        fi
    fi

    # -----------------------------------------------------------------------
    # 4d. --skip-vault on a cluster that runs Vault. setup.sh never uninstalls
    #     Vault: the vault release keeps running, and the Vault resources stay
    #     in the nico-prereqs release until no Deployment in nico-system or
    #     cert-manager Certificate references Vault (_vault_consumers), so
    #     credentials, KEK wrapping, and certificate issuance must have been
    #     moved off Vault beforehand.
    # -----------------------------------------------------------------------
    if [[ "${INSTALL_VAULT:-true}" == "false" ]] && \
       kubectl get statefulset vault -n "${VAULT_NS:-vault}" >/dev/null 2>&1; then
        WARNINGS+=("--skip-vault: a vault StatefulSet is running in namespace ${VAULT_NS:-vault}; setup leaves it running and keeps the Vault resources in the nico-prereqs release until no Deployment in nico-system or cert-manager Certificate references Vault, then removes them — credentials, KEK wrapping, and certificate issuance must already have been moved off Vault (see helm-prereqs/README.md, section \"Installing without Vault\")")
    fi

    # -----------------------------------------------------------------------
    # 4e. --skip-vault with legacy PSM/NSM hook resources (see the function).
    # -----------------------------------------------------------------------
    _check_skip_vault_legacy_flow_managers

    # -----------------------------------------------------------------------
    # 4f. --skip-vault consumers this run does not redeploy (see the function).
    # -----------------------------------------------------------------------
    _check_skip_vault_consumers_not_redeployed

    # -----------------------------------------------------------------------
    # 4g. DPF upgrade source (see the function).
    # -----------------------------------------------------------------------
    if [[ "${INSTALL_DPF:-true}" == "true" ]]; then
        _check_dpf_upgrade_source "${_DPF_TARGET_TAG:-}"
    fi

    if [[ "${INSTALL_DPF:-true}" == "true" ]]; then
        _check_dpf_cluster_mode
    fi
    if [[ "${INSTALL_DPF:-true}" == "true" && -s "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG:-}" ]]; then
        _check_dpf_existing_cluster "${NICO_DPF_EXISTING_CLUSTER_KUBECONFIG}"
    fi

    # -----------------------------------------------------------------------
    # 5. Node resources — at least 3 schedulable nodes required
    # -----------------------------------------------------------------------
    _schedulable=$(kubectl get nodes -o json 2>/dev/null | jq -r '
        .items[] |
        select(
            (.status.conditions[] | select(.type == "Ready") | .status) == "True" and
            ((.spec.taints // []) |
             map(select(.effect == "NoSchedule" or .effect == "NoExecute")) |
             length) == 0
        ) | .metadata.name' | wc -l | tr -d '[:space:]')

    _total=$(kubectl get nodes --no-headers 2>/dev/null | wc -l | tr -d '[:space:]')

    if [[ "${_schedulable}" -lt 3 ]]; then
        _ha_stores="HA Vault and Postgres"
        [[ "${INSTALL_VAULT:-true}" == "false" ]] && _ha_stores="HA Postgres"
        ERRORS+=("Only ${_schedulable}/${_total} nodes are schedulable (Ready + untainted) — at least 3 required for ${_ha_stores}")
    fi

    # -----------------------------------------------------------------------
    # 6. MetalLB BGPPeer node hostnames — verify they exist in this cluster
    #
    # Extracts node names listed under kubernetes.io/hostname in BGPPeer
    # nodeSelectors and checks each one against the actual cluster node list.
    # -----------------------------------------------------------------------
    if [[ -n "${_METALLB_RENDERED}" ]]; then
        _cluster_nodes=$(kubectl get nodes \
            -o jsonpath='{.items[*].metadata.name}' 2>/dev/null)
        # Extract nodeSelector hostnames from BGPPeer resources. Supports both:
        #   matchLabels: kubernetes.io/hostname: node-a
        #   matchExpressions: key: kubernetes.io/hostname, values: [node-a]
        _peer_nodes=$(printf '%s\n' "${_METALLB_RENDERED}" | awk '
            /^---[[:space:]]*$/ {
                in_bgp=0; saw_hostname_key=0; collect_values=0; next
            }
            /^[[:space:]]*kind:[[:space:]]*BGPPeer[[:space:]]*$/ {
                in_bgp=1; next
            }
            !in_bgp { next }
            /^[[:space:]]*kubernetes\.io\/hostname:[[:space:]]*/ {
                val=$0
                sub(/^[[:space:]]*kubernetes\.io\/hostname:[[:space:]]*/, "", val)
                gsub(/#.*$/, "", val)
                gsub(/"/, "", val)
                gsub(/\047/, "", val)
                gsub(/[[:space:]]/, "", val)
                if (length > 0) print val
                next
            }
            /^[[:space:]]*-[[:space:]]*key:[[:space:]]*kubernetes\.io\/hostname[[:space:]]*$/ {
                saw_hostname_key=1; collect_values=0; next
            }
            saw_hostname_key && /^[[:space:]]*values:[[:space:]]*$/ {
                collect_values=1; next
            }
            collect_values && /^[[:space:]]*-[[:space:]]+[^-]/ {
                val=$0
                sub(/^[[:space:]]*-[[:space:]]+/, "", val)
                gsub(/#.*$/, "", val)
                gsub(/"/, "", val)
                gsub(/\047/, "", val)
                gsub(/[[:space:]]/, "", val)
                if (length > 0) print val
                next
            }
            collect_values && $0 !~ /^[[:space:]]*($|#|-)/ {
                saw_hostname_key=0; collect_values=0
            }
        ')

        for _peer_node in ${_peer_nodes}; do
            if ! echo " ${_cluster_nodes} " | grep -qF " ${_peer_node} "; then
                WARNINGS+=("${_METALLB_CFG_LABEL}: BGPPeer references node '${_peer_node}' which was not found in the cluster — run: kubectl get nodes")
            fi
        done
    fi

    # -----------------------------------------------------------------------
    # 7. Per-node checks — kernel parameters + DNS
    #
    # One pod per node using:
    #   hostPID: true      — lets nsenter reach host PID 1's namespaces
    #   privileged: true   — required for nsenter -n (network namespace entry)
    #
    # nsenter -t 1 -n reads sysctl values from the host's network namespace,
    # not the container's (which always has ip_forward=0 by default).
    # The DNS lookup runs in the container's own network namespace so it
    # uses cluster DNS (CoreDNS), not the host's /etc/resolv.conf.
    #
    # Pods are deleted after logs are collected.
    # Override the check image for air-gapped clusters:
    #   export PREFLIGHT_CHECK_IMAGE=my-registry.example.com/busybox:1.36
    # -----------------------------------------------------------------------
    _CHECK_IMAGE="${PREFLIGHT_CHECK_IMAGE:-busybox:1.36}"
    _TS="$(date +%s)"
    _node_names=$(kubectl get nodes \
        -o jsonpath='{.items[*].metadata.name}' 2>/dev/null)

    for _node in ${_node_names}; do
        # Lowercase via tr for portability (bash 3.2 on macOS lacks ${var,,}).
        _safe="$(printf '%s' "${_node}" | tr '[:upper:]' '[:lower:]')"
        _safe="${_safe//[^a-z0-9-]/-}"
        _safe="${_safe:0:40}"
        _pod="nico-pf-${_TS}-${_safe}"
        _PREFLIGHT_PODS+=("${_pod}")

        kubectl apply -f - >/dev/null 2>&1 <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: ${_pod}
  namespace: ${_PREFLIGHT_NS}
  labels:
    nico-preflight: "true"
spec:
  nodeName: ${_node}
  hostPID: true
  restartPolicy: Never
  tolerations:
  - operator: Exists
  containers:
  - name: check
    image: ${_CHECK_IMAGE}
    securityContext:
      privileged: true
    command:
    - sh
    - -c
    - |
      printf "NODE=${_node}\n"
      printf "bridge_nf=%s\n" "\$(nsenter -t 1 -n -- sysctl -n net.bridge.bridge-nf-call-iptables 2>/dev/null || echo MISSING)"
      printf "ip_forward=%s\n" "\$(nsenter -t 1 -n -- sysctl -n net.ipv4.ip_forward 2>/dev/null || echo MISSING)"
      nslookup kubernetes.default.svc.cluster.local >/dev/null 2>&1 \
        && printf "dns=ok\n" || printf "dns=FAIL\n"
    resources:
      requests:
        cpu: 10m
        memory: 16Mi
EOF
    done

    echo "Running per-node checks (sysctl, DNS) across ${#_PREFLIGHT_PODS[@]} node(s)..."

    # Wait up to 120s for all pods to reach Succeeded or Failed
    _deadline=$(( $(date +%s) + 120 ))
    while [[ $(date +%s) -lt "${_deadline}" ]]; do
        _pending=0
        for _pod in "${_PREFLIGHT_PODS[@]}"; do
            _phase=$(kubectl get pod "${_pod}" -n "${_PREFLIGHT_NS}" \
                -o jsonpath='{.status.phase}' 2>/dev/null || echo "Unknown")
            [[ "${_phase}" != "Succeeded" && "${_phase}" != "Failed" ]] && \
                (( _pending++ )) || true
        done
        [[ "${_pending}" -eq 0 ]] && break
        sleep 5
    done

    # Parse and report results
    for _pod in "${_PREFLIGHT_PODS[@]}"; do
        _logs=$(kubectl logs "${_pod}" -n "${_PREFLIGHT_NS}" 2>/dev/null || true)
        _node_label=$(echo "${_logs}" | grep '^NODE='       | cut -d= -f2-)
        _bridge_nf=$( echo "${_logs}" | grep '^bridge_nf='  | cut -d= -f2-)
        _ip_fwd=$(    echo "${_logs}" | grep '^ip_forward='  | cut -d= -f2-)
        _dns=$(       echo "${_logs}" | grep '^dns='         | cut -d= -f2-)
        _label="${_node_label:-${_pod}}"

        if [[ -z "${_logs}" ]]; then
            WARNINGS+=("Node ${_label}: per-node check produced no output — possible image pull timeout; set PREFLIGHT_CHECK_IMAGE to a pre-pulled local image")
            continue
        fi

        [[ "${_bridge_nf}" != "1" ]] && \
            ERRORS+=("Node ${_label}: net.bridge.bridge-nf-call-iptables=${_bridge_nf:-MISSING}  (fix: sysctl -w net.bridge.bridge-nf-call-iptables=1)")
        [[ "${_ip_fwd}" != "1" ]] && \
            ERRORS+=("Node ${_label}: net.ipv4.ip_forward=${_ip_fwd:-MISSING}  (fix: sysctl -w net.ipv4.ip_forward=1)")
        [[ "${_dns}" != "ok" ]] && \
            WARNINGS+=("Node ${_label}: DNS resolution failed for kubernetes.default.svc.cluster.local — check CoreDNS: kubectl get pods -n kube-system -l k8s-app=kube-dns")
    done

    _cleanup_preflight_pods

    # -----------------------------------------------------------------------
    # 8. Temporal/Keycloak database. Resolves temporal.useHaPostgres and
    # keycloak.useHaPostgres for setup.sh phases 7c/7d/7f, and warns while
    # either stays on the deprecated standalone postgres.postgres StatefulSet.
    # Stops setup before it moves a database off the StatefulSet without a
    # complete migration. See "Consolidating Temporal/Keycloak onto
    # nico-pg-cluster" in README.md. Only phase 7 uses these databases, so a
    # --skip-rest run skips the section rather than stop on errors about them.
    # -----------------------------------------------------------------------
    if [[ "${SKIP_REST:-false}" != "true" ]]; then
        _resolve_use_ha_postgres temporal
        _TEMPORAL_USE_HA_POSTGRES="${_USE_HA_POSTGRES}"
        _resolve_use_ha_postgres keycloak
        _KEYCLOAK_USE_HA_POSTGRES="${_USE_HA_POSTGRES}"

        # Also read by setup.sh for its closing summary.
        _STANDALONE_PG_WORKLOADS=""
        [[ "${_TEMPORAL_USE_HA_POSTGRES}" == "false" ]] && _STANDALONE_PG_WORKLOADS="Temporal"
        [[ "${_KEYCLOAK_USE_HA_POSTGRES}" == "false" ]] && \
            _STANDALONE_PG_WORKLOADS="${_STANDALONE_PG_WORKLOADS:+${_STANDALONE_PG_WORKLOADS} and }Keycloak"
        _STANDALONE_PG_HINT="Migrate to nico-pg-cluster with the guide in helm-prereqs/README.md, \"Consolidating Temporal/Keycloak onto nico-pg-cluster\""
        if [[ "$(_yaml_toplevel_value "${_SITE_VALUES_CFG}" postgresql enabled)" == "false" ]]; then
            _STANDALONE_PG_HINT="Move them onto an external or out-of-band PostgreSQL as helm-prereqs/README.md, \"Using an external or out-of-band PostgreSQL\", describes"
        fi
        if [[ -n "${_STANDALONE_PG_WORKLOADS}" ]]; then
            WARNINGS+=("Deprecated: the standalone postgres.postgres StatefulSet still serves ${_STANDALONE_PG_WORKLOADS}. Support for it will be removed in 2.5. ${_STANDALONE_PG_HINT}")
        fi

        # auto never moves a deployed database, so only an explicit value can.
        # These errors stop setup even under -y. Phase 7d doesn't deploy a
        # Keycloak that nico-rest.yaml disables.
        if [[ -n "${_TEMPORAL_USE_HA_POSTGRES}" ]] && _can_move_db temporal; then
            _check_db_cutover temporal "${_TEMPORAL_USE_HA_POSTGRES}"
        fi
        if [[ -n "${_KEYCLOAK_USE_HA_POSTGRES}" ]] \
            && [[ "$(_yaml_toplevel_value "${_REST_VALUES_CFG}" keycloak enabled)" == "true" ]]; then
            if _can_move_db keycloak; then
                _check_db_cutover keycloak "${_KEYCLOAK_USE_HA_POSTGRES}"
            fi
            if [[ "${_KEYCLOAK_USE_HA_POSTGRES}" == "true" ]]; then
                _check_keycloak_ns
            fi
        fi
    fi

fi  # _CLUSTER_REACHABLE

# ---------------------------------------------------------------------------
# 9. Registry/image access - validate the exact image refs setup.sh will use.
#    The host check stays a warning for air-gapped/preloaded environments, but
#    invalid provided credentials or missing rendered Core tags are hard errors.
# ---------------------------------------------------------------------------
if [[ -n "${NICO_IMAGE_REGISTRY:-}" ]] && command -v curl &>/dev/null; then
    _reg_host="${NICO_IMAGE_REGISTRY%%/*}"
    # curl already prints 000 on transport failure, so an appended fallback
    # would corrupt the value ("000\n000") and skip the unreachable path.
    if ! _http_code=$(curl --connect-timeout 5 --max-time 10 \
        -o /dev/null -w "%{http_code}" \
        "https://${_reg_host}/v2/" 2>/dev/null); then
        _http_code="000"
    fi
    if [[ "${_http_code}" == "000" ]]; then
        # Air-gapped/preloaded environments legitimately have no registry
        # access, so an unreachable host stays a warning and the per-image
        # checks are skipped rather than piling on hard errors.
        WARNINGS+=("Registry '${_reg_host}' is not reachable (connection failed) — check network access; image pull-access validation skipped, image pulls will fail unless images are preloaded")
    else
        _validate_nico_core_image_access
    fi
elif [[ "${SKIP_CORE:-false}" != "true" && -n "${NICO_IMAGE_REGISTRY:-}" && -n "${NICO_CORE_IMAGE_TAG:-}" ]]; then
    ERRORS+=("'curl' not found in PATH - required to validate NICo Core image pull access before setup.sh proceeds")
fi

# ---------------------------------------------------------------------------
# 10. NICo REST source tree and Helm charts (in-tree)
#
# The REST stack lives in this repo under rest-api/. No separate clone is
# supported any more; the legacy NICO_REST_REPO / NICO_REPO env vars and the
# sibling-directory fallbacks were removed once rest-api/ became part of
# core. The REST Helm charts live under helm/rest/. If either path is missing,
# the checkout is broken — error out so the user fixes it rather than
# installing a half-stack.
# ---------------------------------------------------------------------------
NICO_REST_DIR=""
NICO_REST_HELM_DIR=""
_NICO_REST_ENABLED=true
[[ "${SKIP_REST:-false}" == "true" ]] && _NICO_REST_ENABLED=false

if ${_NICO_REST_ENABLED}; then
    _NICO_REST_CANDIDATE="${SCRIPT_DIR}/../rest-api"
    _NICO_REST_HELM_CANDIDATE="${SCRIPT_DIR}/../helm/rest"
    if [[ -d "${_NICO_REST_CANDIDATE}" ]]; then
        NICO_REST_DIR="$(cd "${_NICO_REST_CANDIDATE}" && pwd)"
    else
        ERRORS+=("rest-api/ not found at ${_NICO_REST_CANDIDATE} — check out the full core repo, or pass --skip-rest if you only need the infra prereqs.")
    fi
    if [[ -d "${_NICO_REST_HELM_CANDIDATE}/nico-rest" && -d "${_NICO_REST_HELM_CANDIDATE}/nico-rest-site-agent" ]]; then
        NICO_REST_HELM_DIR="$(cd "${_NICO_REST_HELM_CANDIDATE}" && pwd)"
    else
        ERRORS+=("REST Helm charts not found under ${_NICO_REST_HELM_CANDIDATE} — expected nico-rest and nico-rest-site-agent charts.")
    fi
fi

# ---------------------------------------------------------------------------
# Output and prompts
# ---------------------------------------------------------------------------
_print_separator() { echo "---------------------------------------------------------------------"; }

if [[ ${#BLOCKING_ERRORS[@]} -gt 0 ]]; then
    ERRORS+=("${BLOCKING_ERRORS[@]}")
fi

if [[ ${#ERRORS[@]} -eq 0 && ${#WARNINGS[@]} -eq 0 ]]; then
    if ${_NICO_REST_ENABLED}; then
        echo "Pre-flight OK  (NICo REST source: ${NICO_REST_DIR}, charts: ${NICO_REST_HELM_DIR})"
    else
        echo "Pre-flight OK  (NICo REST skipped)"
    fi
    if ${_SOURCED}; then return 0; else exit 0; fi
fi

echo ""
_print_separator
echo "  PRE-FLIGHT CHECK RESULTS"
_print_separator

if [[ ${#ERRORS[@]} -gt 0 ]]; then
    echo ""
    echo "  ERRORS (setup will fail without these):"
    for _e in "${ERRORS[@]}"; do
        echo "    ✗  ${_e}"
    done
fi

if [[ ${#WARNINGS[@]} -gt 0 ]]; then
    echo ""
    echo "  WARNINGS (setup may fail or be incomplete):"
    for _w in "${WARNINGS[@]}"; do
        echo "    ⚠  ${_w}"
    done
fi

echo ""
_print_separator

# Warnings only — default continue
if [[ ${#ERRORS[@]} -eq 0 ]]; then
    if [[ "${AUTO_YES:-false}" == "true" ]]; then
        echo "  Warnings noted — continuing."
    else
        echo ""
        read -r -p "  ➤  Warnings above noted. Continue anyway? [Y/n]: " _reply
        echo ""
        if [[ ! "${_reply:-Y}" =~ ^[Yy]$ ]]; then
            echo "  Aborted."
            if ${_SOURCED}; then return 1; else exit 1; fi
        fi
    fi
    if ${_SOURCED}; then return 0; else exit 0; fi
fi

# Hard errors require an explicit override; database safety errors always abort.
if [[ ${#BLOCKING_ERRORS[@]} -gt 0 ]]; then
    echo "  Some errors above block setup even with --ignore-preflight-errors. Fix them and re-run setup.sh."
    if ${_SOURCED}; then return 1; else exit 1; fi
fi
if [[ "${IGNORE_PREFLIGHT_ERRORS:-false}" == "true" ]]; then
    echo "  Errors above ignored — continuing (--ignore-preflight-errors set). Setup may fail."
    if ${_SOURCED}; then return 0; else exit 0; fi
fi

echo "  Fix the errors above and re-run setup.sh, or pass --ignore-preflight-errors to continue explicitly."
if ${_SOURCED}; then return 1; else exit 1; fi
