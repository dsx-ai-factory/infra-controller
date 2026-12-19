# DPF Setup for NICo Integration

## Introduction

NICo supports two ways of provisioning DPUs:

1. iPXE based
1. DPF based

This manual covers deployment of **DPF based** provisioning as it is used by NICo.
It assumes that a working Kubernetes cluster is already available, and is intentionally
agnostic to the specific cluster implementation (kubeadm, k3s, RKE2, managed clouds, etc.)—any
conformant cluster that satisfies the DPF prerequisites is acceptable.

This guide is **not a replacement** for the official DPF documentation. The
authoritative source for installing and configuring DPF is the [upstream guide](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/getting-started/dpf-zero-trust.md).

NICo is designed to follow the Zero-Trust use case detailed in the DPF documentation: [DPF Zero-Trust Mode - HBN Usecase](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/user-guides/zero-trust/use-cases/hbn/README.md).

Distinguish managed-host DPUs from DPUs in the site controller nodes. NICo
does not provision the site controller's own DPUs. Provision those separately
before creating Kubernetes, following the
[Site Controller Node DPU Requirements](../getting-started/quick-start.md#site-controller-node-dpu-requirements)
and the [Control-Plane Network Requirements](https://github.com/dsx-ai-factory/infra-controller/blob/main/scripts/control-plane-dpu/control-plane-network.md).
Advice about NIC mode in a DPF host-provisioning workflow does not replace
those control-plane requirements; the documented BlueField-3 site controller
setup uses DPU mode.

Follow the upstream guide for the base installation. This page describes the
additional setup for NICo. The examples use the DPF release in
`helm-prereqs/dpf-versions.toml`, which also defines the minimum version NICo
accepts. Refer to [DPF Installation](#2-dpf-installation).

The guide is organized into the following sections:

1. **Prerequisites** — work that must be done before installing DPF.
1. **DPF Installation** — NICo-relevant notes when installing the DPF operator.
1. **Post-Installation Configuration** — the cluster state and NICo configuration that must be in place after DPF is installed and before NICo starts.
1. **Start carbide-api** — what NICo creates on startup, and when a restart is required to apply later DPF config changes.

<Note title="Notes">
1. NICo expects DPF to be installed and configured on the same Kubernetes cluster where NICo (the controller) runs.
1. When `[dpf].enabled = true`, DPF is the default per-host provisioning strategy. A warning is displayed for hosts that are not configured to use DPF.
</Note>
---

## Automated install (default) with setup.sh

For clusters bootstrapped with `helm-prereqs/setup.sh`, DPF installs **by
default** — the entire DPF installation **and** carbide-api enablement below is
automated end-to-end. The DPF operator stack installs as **phase 5b** (before
NICo Core); phase 6 deploys Core once with carbide-api DPF enabled.
DPF provisions managed-host DPUs. Setup enables DPF by default regardless of
site controller hardware. For deployments that do not use DPF, follow the
opt-out steps in [Choose Whether to Install DPF](../getting-started/quick-start.md#choose-whether-to-install-dpf).

The DPUs join a [Kamaji cluster](#33a-kamaji-cluster) that setup creates, or an
[existing Kubernetes cluster](#33b-existing-cluster) that the site already runs.

```bash
export NICO_DPF_DPU_INTERFACE=<controller-interface>   # keepalived interface for the DPU cluster VIP
export NICO_DPF_DPU_CLUSTER_VIP=<vip>                  # VIP the DPUs use to reach their control plane
export NICO_DPF_METALLB_POOL=<pool>                    # optional: MetalLB pool advertising the VIP
# Or use an existing Kubernetes cluster as the DPU cluster instead of Kamaji
# (§3.3.b). It replaces the three variables above.
# export NICO_DPF_EXISTING_CLUSTER_KUBECONFIG=/path/to/dpu-cluster-admin.kubeconfig
# Optional: seed a persistent watched version-0 credential Secret.
# export NICO_DPF_BMC_ROOT_PASSWORD=<existing-site-wide-password>
# Optional: pin NICo-owned DPF service chart versions when testing a dev/PR
# image whose baked-in version was never published to the chart registry.
# Point at the latest published version (e.g. most recent main build tag).
# export NICO_DPF_DPU_AGENT_CHART_VERSION=<published-version>
# export NICO_DPF_FMDS_CHART_VERSION=<published-version>
# export NICO_DPF_DHCP_SERVER_CHART_VERSION=<published-version>
# export NICO_DPF_OTEL_CHART_VERSION=<published-version>
./setup.sh                                             # DPF installs by default; add --skip-dpf to opt out
```

The following table maps the sections on this page to what the run does:

| Manual section | Automated by setup.sh |
| -------------- | --------------------- |
| §1.1 [Namespace](#11-create-the-dpf-operator-namespace) | Creates `dpf-operator-system`. |
| §1.2 [Secrets](#12-image-pull-and-helm-repository-credentials) | Creates `hbn-user-password` (generated once), `dpf-pull-secret` / `nico-pull-secret` (from `NICO_DPF_NGC_API_KEY` / `NICO_DPF_NICO_NGC_API_KEY`, defaulting to `REGISTRY_PULL_SECRET`), and the three Argo CD repository Secrets (GA repo URLs; override with `NICO_DPF_HELM_REPO_OCI/HTTPS/CARBIDE`). |
| §1.4 [Cert-manager policy](#14-cert-manager-policy-and-rbac-for-dpf) | Applied only when the approver-policy CRD exists. The stock helm-prereqs cert-manager does **not** run approver-policy, so this is normally skipped. |
| [Prerequisites](#1-prerequisites) (Argo CD, Kamaji, NFD, maintenance-operator) | Installed with the versions and values in `helm-prereqs/helmfile.yaml`. Setup reuses cert-manager and local-path-provisioner from the base install.<br/><br/>For Kamaji, setup breaks a startup deadlock between the controller and the admission webhook for the `default` DataStore.<br/><br/>If you use an [existing DPU cluster](#33b-existing-cluster), set `NICO_DPF_EXISTING_CLUSTER_KUBECONFIG`. Setup skips Kamaji and its bootstrap workaround.<br/><br/>Kamaji follows the DPF v30.0.0 prerequisite list. That list also names cert-manager v1.21.1, Argo CD 10.2.2, maintenance-operator 0.4.0, and NFD 0.19.0. helm-prereqs ships cert-manager v1.17.1, Argo CD 9.4.1, maintenance-operator 0.3.0, and NFD 0.18.3. |
| §2 [Operator install](#2-dpf-installation) | Installs `deploy/charts/dpf-operator` from a `NVIDIA/doca-platform` checkout at the reviewed commit this repository pins. Two source paths enforce that commit: the `helm-prereqs/doca-platform` git submodule in a git checkout (initialized automatically), or a shallow clone of the commit in `helm-prereqs/doca-platform.pin` when running from the packaged `nico-prereqs` chart. `NICO_DPF_SRC` overrides both with an operator-managed local checkout (air-gapped sites); keep it at the pinned commit, because setup.sh installs whatever it contains and only warns when its HEAD differs from the pin.<br/><br/>The in-repo source chart ships an empty `controllerManager.image`, so setup.sh sets it to `nvcr.io/nvidia/doca/dpf-system:$NICO_DPF_IMAGE_TAG` (the tag defaults to the version in `helm-prereqs/dpf-versions.toml`, and `NICO_DPF_IMAGE_REPO` overrides the repository).<br/><br/>The GA `nvidia/doca` images are **public**, so they pull anonymously by default - a registry-scoped pull secret without `nvidia/doca` entitlement makes nvcr.io 403 the pull. Set `NICO_DPF_IMAGE_PULL_SECRET` only for private DPF/DOCA registries. |
| §3.1 [RBAC](#31-rbac-for-the-nico-orchestrator) | Created by the NICo Core chart (`nico-api.dpf.rbacCreate=true`, set automatically) — the Role/RoleBinding subject is the chart's actual ServiceAccount. |
| §3.2–3.4 CRs  | [DPFOperatorConfig](#32-dpfoperatorconfig) (API VIP/port derived from the `kubernetes` Endpoints unless `NICO_DPF_K8S_API_VIP/PORT` are set, CoreDNS upstream from the Kea `nameservers` value unless `NICO_DPF_COREDNS_UPSTREAM` is set), [DPUCluster](#33-dpucluster), and the optional [VIP LoadBalancer Service](#34-vip-loadbalancer-service-and-endpoints) are applied from `helm-prereqs/operators/dpf/`.<br/><br/>With `NICO_DPF_EXISTING_CLUSTER_KUBECONFIG` set, setup stores the current context of that kubeconfig in the `carbide-dpf-cluster-existing-kubeconfig` Secret, turns the Kamaji cluster manager off and the static one on, and applies the [existing-cluster `DPUCluster`](#33b-existing-cluster). It creates no VIP Service. |
| §3.5 [Site config](#35-enable-dpf-in-the-nico-site-config) + §4 [Enablement](#4-start-carbide-api-to-create-the-dpf-initialization-objects) | `setup.sh` renders `[dpf].enabled = true` and deploys Core once after the DPF prerequisites are ready. carbide-api initializes the DPF SDK and creates the BFB, DPUFlavor, and DPUDeployment on that first startup.<br/><br/>When `NICO_DPF_BMC_ROOT_PASSWORD` is set, setup creates or reuses a persistent watched version-0 credential Secret after deployment is accepted and configures local ownership before that rollout. Declining deployment leaves the Secret untouched. Otherwise the credential may come from an operator-managed credential-file Secret or be configured through the API later. In `local_first` or `backend` mode, a fresh site starts without it and Core retries every 60 seconds until it creates the `bmc-shared-password` Secret. Authoritative `local` mode requires version 0 before startup when v0 is current or the current target cannot be resolved. |

[Per-host enablement](#37-mark-hosts-as-dpf-managed-in-expected-machines) (§3.7) and the [CLI appendix](#appendix-nico-admin-cli-dpf-command-reference) still apply unchanged. The sections below remain the reference for what is being installed, for manual installs, and for environments not using `setup.sh`.

### BMC root availability

NICo uses the site-wide BMC root credential to create the shared Secret for
DPF. In `local_first` or `backend` mode, a fresh site can start before the
credential is configured. NICo logs a warning and retries publication every
60 seconds. Registration that uses the shared password waits for the Secret.
The API and DPF initialization resources remain available.
Authoritative `local` mode instead requires local version 0 before Core starts
on both fresh and existing DPF sites whenever v0 is current or the current
target cannot be resolved. If the rotation target cannot be read, a present
local v0 permits startup and retry.

To seed the credential during installation, set the optional
`NICO_DPF_BMC_ROOT_PASSWORD`. Setup creates and mounts
`nico-system/nico-bmc-v0-credentials` after you accept Core deployment (or
pass `-y`) and before Core starts. It reuses the Secret on later
DPF-enabled Core deployments and rejects a different value. Sites combining
the BMC root with other local credentials can instead mount their own watched
credential-file Secret. Otherwise configure the BMC root through the API later.
All paths are described in [§3.6](#36-set-the-site-wide-bmc-root-credential).

<Info title="Clusters without DPUs">
The DPF operator, Kamaji `DPUCluster`, and carbide-api all come up, but `DPFOperatorConfig` stays `Ready=False` until its DPU-side services (multus, flannel, sriov-device-plugin, ovs-cni, sfc-controller, and so on) schedule — which needs actual DPU nodes. On a cluster with no BlueField hardware this is expected, not an error.
</Info>

---

## 1. Prerequisites

The official DPF guide lists a set of [cluster-level prerequisites](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/getting-started/helm-prerequisites.md) (Argo CD, cert-manager and others, and Kamaji unless you use an [existing DPU cluster](#33b-existing-cluster)). Follow that guide for those components.

NICo reuses several of those same components (notably Argo CD and cert-manager). If they are already installed for NICo, **do not reinstall them** — only configure the missing pieces and adapt the existing installations so DPF can use them. The subsections below cover the prerequisite configuration that is specific to a NICo + DPF deployment.

### 1.1. Create the DPF operator namespace

All DPF operator workloads, secrets, ConfigMaps, and CRs live in the
`dpf-operator-system` namespace. Create it idempotently:

```bash
kubectl get namespace dpf-operator-system &>/dev/null \
  || kubectl create namespace dpf-operator-system
```

### 1.2. Image pull and helm repository credentials

Access to the DPF staging Helm chart and related container images requires authentication through NVIDIA NGC. Both the DPF operator and the workloads it deploys will need credentials for pulling Helm charts and container images from private registries. Refer to the [Using Private Registries](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/advanced-configuration/using-private-registries.md) section of the DPF documentation for detailed instructions.

#### 1.2.a. `hbn-user-password` Secret

A random local credential pair used by the HBN (Host-Based Networking) DPUService,
which runs FRR on the DPU. The DPF operator picks this Secret up by label.

```bash
kubectl -n dpf-operator-system create secret generic hbn-user-password \
  --from-literal=password=`tr -dc 'a-z0-9' < /dev/urandom | head -c 10` \
  || kubectl get secret hbn-user-password -n dpf-operator-system

kubectl -n dpf-operator-system label secret hbn-user-password \
  dpu.nvidia.com/image-pull-secret=""
```

The `dpu.nvidia.com/image-pull-secret=""` label is a DPF convention that tells
the operator *"propagate this Secret into DPUService image-pull secrets."* The
label is reused even though this is not strictly an image-pull Secret — DPF's
controllers selector-match on this label to mirror Secrets onto the DPU
cluster.

#### 1.2.b. `dpf-pull-secret` docker-registry Secret

Credentials for `nvcr.io`, used by the DPF operator and by the operands it
deploys to pull staging images.

```bash
kubectl -n dpf-operator-system create secret docker-registry dpf-pull-secret \
  --docker-server=nvcr.io \
  --docker-username='$oauthtoken' \
  --docker-password="$NGC_API_KEY" \
  || kubectl get secret dpf-pull-secret -n dpf-operator-system

kubectl -n dpf-operator-system label secret dpf-pull-secret \
  dpu.nvidia.com/image-pull-secret=""
```

#### 1.2.c. Secret to pull NICo docker service images

Credentials for `nvcr.io`, used by the DPF operator to download NICo
service images.

```bash
kubectl -n dpf-operator-system create secret docker-registry nico-pull-secret \
  --docker-server=nvcr.io \
  --docker-username='$oauthtoken' \
  --docker-password="$NGC_API_KEY_WITH_NICO_DOCKER_IMAGE_ACCESS" \
  || kubectl get secret nico-pull-secret -n dpf-operator-system

kubectl -n dpf-operator-system label secret nico-pull-secret \
  dpu.nvidia.com/image-pull-secret=""
```

#### 1.2.d. Argo CD repository Secrets for Helm charts

DPF pulls several Helm charts via Argo CD. Apply the following Secrets so that
Argo CD can authenticate to the NGC Helm repositories:

<Note>
Secrets must live in the namespace where Argo CD is installed, and `overrides.argoCDNamespace` in the [DPFOperatorConfig](#32-dpfoperatorconfig) must match. The examples below use `argocd`; `setup.sh` (DPF default) installs Argo CD into `dpf-operator-system` (same as upstream's prereqs helmfile) and creates these Secrets there.
</Note>

```yaml
---
apiVersion: v1
kind: Secret
metadata:
  name: ngc-doca-oci-helm
  namespace: argocd
  labels:
    argocd.argoproj.io/secret-type: repository
stringData:
  name: nvstaging-doca-oci
  url: nvcr.io/nvstaging/doca
  type: helm
  password: $NGC_API_KEY
data:
  # $oauthtoken base64 encoded. This prevents envsubst from substituting the value.
  username: JG9hdXRodG9rZW4=
    ## true
  enableOCI: dHJ1ZQ==
---
apiVersion: v1
kind: Secret
metadata:
  name: ngc-doca-https-helm
  namespace: argocd
  labels:
    argocd.argoproj.io/secret-type: repository
stringData:
  name: nvstaging-doca-https
  url: https://helm.ngc.nvidia.com/nvstaging/doca
  type: helm
  password: $NGC_API_KEY
data:
  username: JG9hdXRodG9rZW4=
---
apiVersion: v1
kind: Secret
metadata:
  name: ngc-carbide-https-helm
  namespace: argocd
  labels:
    argocd.argoproj.io/secret-type: repository
stringData:
  name: nvstaging-carbide-https
  url: https://helm.ngc.nvidia.com/0837451325059433/carbide-dev
  type: helm
  password: $NGC_API_KEY
data:
  username: JG9hdXRodG9rZW4=
```

Each Secret is labelled `argocd.argoproj.io/secret-type: repository`, which is
how Argo CD discovers Helm repositories.

Important: the `url` field must not end with a `/`, as any difference in the `url` (including an extra slash) will prevent Argo CD from matching the repository to the correct Secret.

The URLs below show the **staging** repos. `setup.sh` instead defaults to the
**GA public** DOCA repos (`nvcr.io/nvidia/doca`,
`https://helm.ngc.nvidia.com/nvidia/doca`) and the private carbide-dev repo, and
lets you override them with `NICO_DPF_HELM_REPO_OCI` / `_HTTPS` / `_CARBIDE`.
Whichever you use, each Secret's `url` must **exactly** match the `helm_repo_url`
that carbide-api requests for that service (its `[dpf.services.*]` config, §3.5),
or Argo CD cannot match the repository and the pull fails.

| Secret name | Repo URL (staging example) | Type | Used by |
| --- | --- | --- | --- |
| `ngc-doca-oci-helm` | `nvcr.io/nvstaging/doca` | OCI helm | DPF operator chart pulls |
| `ngc-doca-https-helm` | `https://helm.ngc.nvidia.com/nvstaging/doca` | HTTPS helm | DTS / DOCA-HBN DPUService charts |
| `ngc-carbide-https-helm` | `https://helm.ngc.nvidia.com/0837451325059433/carbide-dev` | HTTPS helm | Carbide-private NICo DPUService charts |

### 1.3. Internet access for DPUs

After a DPU joins the DPU cluster, containerd on the DPU must be able to pull
container images from external registries (e.g. `nvcr.io`). Two approaches exist:

**Option A — ACL softening for DPU egress.** Open the required egress paths in your
network ACLs so DPUs can reach the container registries directly. Consult your
network team for the specific rules required.

**Option B — HTTPS proxy in the host cluster.** Deploy an HTTPS-capable forward
proxy (e.g. a SOCKS5 proxy exposed via a Kubernetes Service) that DPUs can reach and
that can forward requests onward to the internet. NICo can configure containerd on
each DPU to route image-pull traffic through the proxy at provisioning time; see
section 3.5 for the TOML configuration.

### 1.4. Cert-manager policy and RBAC for DPF

DPF relies on cert-manager to mint short-lived certificates. If the cluster
runs `approver-policy` (CRD `policy.cert-manager.io/CertificateRequestPolicy`),
**no CSR will be approved unless a matching policy whitelists it**, and DPF's
CSRs will hang in `Pending` indefinitely.

Two objects must therefore be installed:

1. A `CertificateRequestPolicy` that is permissive for the
   `dpf-operator-system` namespace.
1. A `ClusterRole` + `ClusterRoleBinding` granting cert-manager itself the
   `use` verb on that policy.

> **Note**: The policy and role below use wildcard (`*`) values for
> convenience. In production, the exact set of allowed names, SANs, and usages
> should be tightened with help from the DPF team.

#### `policy.yaml`

```yaml
---
apiVersion: policy.cert-manager.io/v1alpha1
kind: CertificateRequestPolicy
metadata:
  labels:
    argocd.argoproj.io/instance: dpf-pki-policies
  name: dpf-approval-policy
spec:
  selector:
    namespace:
      matchNames: [dpf-operator-system]
    issuerRef:
      name: '*'
      kind: '*'
      group: '*'
  allowed:
    commonName:
      value: '*'
    dnsNames:
      values: ['*']
    ipAddresses:
      values: ['*']
    uris:
      values: ['*']
    emailAddresses:
      values: ['*']
    isCA: true
    usages:
      - server auth
      - client auth
      - digital signature
      - key encipherment
```

This allows any CertificateRequest in the `dpf-operator-system` namespace,
against any issuer, with any SAN (DNS / IP / URI / email), CA or not, with the
listed usages.

#### `rbac-role.yaml`

```yaml
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: cert-manager-policy:dpf-approval-policy
rules:
  - apiGroups: [policy.cert-manager.io]
    resources: [certificaterequestpolicies]
    verbs: [use]
    resourceNames: [dpf-approval-policy]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: cert-manager-policy:dpf-approval-policy
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: cert-manager-policy:dpf-approval-policy
subjects:
  - kind: ServiceAccount
    name: cert-manager
    namespace: cert-manager
```

Without this binding cert-manager's controller cannot reference the policy and
**all DPF CSRs will hang in pending**.

---

## 2. DPF Installation

Follow the [upstream DPF installation guide](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/getting-started/dpf-zero-trust.md) for the actual install procedure.
Install the version in `helm-prereqs/dpf-versions.toml`, as the examples below
do. The commands in the upstream guides name v26.8.0, which NICo does not accept.

Run these examples from the repository root. The version reader requires
Python 3.11 or later, or Python 3 with the `tomli` package installed.

To install the chart published in the NGC Helm repository:

```bash
REGISTRY="https://helm.ngc.nvidia.com/nvidia/doca"
DPF_VERSION="$(python3 helm-prereqs/read-dpf-version.py)" &&
helm repo add --force-update dpf-repository "$REGISTRY" &&
helm repo update &&
helm upgrade --install -n dpf-operator-system \
  --set "enableNodeFeatureRules=false" \
  dpf-operator dpf-repository/dpf-operator --version="v${DPF_VERSION}"
```

Alternatively, install from the pinned `helm-prereqs/doca-platform` submodule,
as `setup.sh` does by default. The source chart requires explicit image settings.

```bash
NICO_DPF_IMAGE_REPO="nvcr.io/nvidia/doca/dpf-system"
DPF_VERSION="$(python3 helm-prereqs/read-dpf-version.py)" &&
helm upgrade --install -n dpf-operator-system \
  --set "enableNodeFeatureRules=false" \
  --set "controllerManager.image.repository=$NICO_DPF_IMAGE_REPO" \
  --set "controllerManager.image.tag=v${DPF_VERSION}" \
  dpf-operator ./helm-prereqs/doca-platform/deploy/charts/dpf-operator
```

The public `nvcr.io/nvidia/doca` operator image pulls anonymously, so no pull
secret is set by default (matching `setup.sh`). Add
`--set "imagePullSecrets[0].name=<secret>"` (what `setup.sh` does when
`NICO_DPF_IMAGE_PULL_SECRET` is set) **only** when pulling the operator image
from a private registry or mirror - a registry-scoped secret without
`nvidia/doca` entitlement turns a working public pull into a 403.

NICo-specific notes on the parameters:

- `enableNodeFeatureRules=false` — the chart's bundled `NodeFeatureRule`
  resources are disabled because nodes are labeled via NFD's own configuration
  (relying on PCI class `0200`).
- `controllerManager.image.repository` / `.tag` - the in-repo source chart
  leaves the operator image empty (CI stamps it when publishing to NGC), so
  `setup.sh` sets them from `NICO_DPF_IMAGE_REPO` (default
  `nvcr.io/nvidia/doca/dpf-system`) and `NICO_DPF_IMAGE_TAG` (default
  the version in `helm-prereqs/dpf-versions.toml`). The published NGC chart already carries them.

---

## 3. Post-Installation Configuration (before NICo starts)

Once the DPF operator is running, the following objects must be applied
**before NICo is started**. They configure the DPF operator for NICo's
provisioning model and grant the orchestrator the access it needs.

### 3.1. RBAC for the NICo orchestrator

The NICo orchestrator's ServiceAccount needs access to the DPF custom
resources in `dpf-operator-system`. This is a **namespaced Role +
RoleBinding** scoped to `dpf-operator-system` — cluster-admin is *not*
required.

This Role trusts NICo to read, list, create, and delete every Secret in the DPF
namespace, including `bmc-shared-password` and registry credentials. NICo's cleanup
code limits deletion to Secrets with the matching device label and a generated
name (`<device-id>-initial` or `<device-id>-v<version>`). NICo enforces these
ownership checks itself; Kubernetes RBAC grants access throughout the namespace.

<Note>
On a NICo 2.5 site with DPF 30.0.0 or later, NICo registers each new DPUDevice
with its own immutable, version-labeled BMC credential Secret containing the
DPU's established ingestion password, including retained credentials.
Registration preserves existing DPUDevice credential references.

Reset, forced deletion, and decommissioning wait for the host's DPUNode,
DPUDevices, and DPUs to drain before deleting its credential Secrets. Forced
deletion can bypass this wait with `allow_delete_with_orphaned_dpf_crds`, leaving
resources for manual cleanup.

If Secret creation succeeds but DPUDevice creation fails, NICo retries registration
using the existing Secret only when its device and version labels, password, type,
and immutability match and it is not being deleted. A conflicting Secret blocks
registration until you reset or force-delete the host and let credential Secret
cleanup finish.

On a DPF-ingested host, NICo selects a DPU for BMC root rotation when an
operator forces rotation, or when site-wide BMC rotation is enabled and the
DPU is behind the target and not quarantined. NICo creates a per-DPU Secret
for the target version, updates the DPUDevice reference, and waits for DPF to
report the credential as ready. Follow the
[rotation prerequisites](#rotate-a-dpu-that-uses-the-shared-secret) before
staging a site-wide target.

On BF4, DPF applies the root password to the `service`
account when the BMC exposes that account through Redfish. The separate
`credential rotate --type=dpu-bmc-service` target applies to NICo-managed
service-account rotation outside the DPF-managed host workflow. The host BMC
continues to use Redfish.

Force deletion can interrupt a versioned rotation. When DPF might have changed
the root password, NICo preserves the recovery credentials and verifies the
active password before re-ingestion.

The DPF simulator does not write `status.bmcCredentialSecretName` or the
`BMCCredentialsReady` condition on a DPUDevice, and this rotation waits for
both. Refer to
[Per-DPU BMC credentials](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/k8s/dpf-sim-controller/README.md#per-dpu-bmc-credentials).
</Note>

<Note>
On chart-based deployments, this Role/RoleBinding is created by the
NICo Core chart itself (`nico-api.dpf.rbacCreate=true`, set automatically by `setup.sh`, and the DPF default), with the subject bound to the chart's actual ServiceAccount (`nico-api` in `nico-system` by default).

Apply the manifest below only on deployments that do not use the chart, and adjust the RoleBinding subject to your deployment's ServiceAccount name and namespace (for example, `carbide-api` / `forge-system` on legacy carbide-named deployments).
</Note>

```yaml
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: nico-api-dpf
  namespace: dpf-operator-system
rules:
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["bfbs"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["bluefieldsoftwares"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpus"]
    verbs: ["get", "list", "watch", "patch", "delete"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpudevices"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpunodes"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpunodemaintenances"]
    verbs: ["get", "patch"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpuflavors"]
    verbs: ["get", "create"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpuflavortemplates"]
    verbs: ["get", "create"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpusets"]
    verbs: ["get"]
  - apiGroups: ["provisioning.dpu.nvidia.com"]
    resources: ["dpuclusters"]
    verbs: ["get", "list"]
  - apiGroups: ["svc.dpu.nvidia.com"]
    resources: ["dpudeployments"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["svc.dpu.nvidia.com"]
    resources: ["dpuservices", "dpuservicechains"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["svc.dpu.nvidia.com"]
    resources: ["dpuserviceinterfaces", "dpuservicetemplates", "dpuserviceconfigurations", "dpuservicenads"]
    verbs: ["get", "list", "create", "patch", "delete"]
  - apiGroups: ["operator.dpu.nvidia.com"]
    resources: ["dpfoperatorconfigs"]
    verbs: ["get", "patch"]
  - apiGroups: [""]
    resources: ["secrets"]
    verbs: ["get", "list", "create", "delete"]
  - apiGroups: [""]
    resources: ["secrets"]
    resourceNames: ["bmc-shared-password"]
    verbs: ["get", "patch"]
  - apiGroups: [""]
    resources: ["configmaps"]
    verbs: ["get", "create"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: nico-api-dpf
  namespace: dpf-operator-system
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: Role
  name: nico-api-dpf
subjects:
  - kind: ServiceAccount
    # Adjust to your deployment's API ServiceAccount. Chart-based deployments
    # use nico-api/nico-system (and the chart creates this binding itself);
    # legacy carbide-named deployments use carbide-api/forge-system.
    name: nico-api
    namespace: nico-system
```

### 3.2. `DPFOperatorConfig`

This is the operator-level CR that tells DPF how to behave in a NICo environment. For more information about the available fields and their details, refer to the official DPF guide.

```yaml
---
apiVersion: operator.dpu.nvidia.com/v1alpha1
kind: DPFOperatorConfig
metadata:
  name: dpfoperatorconfig
  namespace: dpf-operator-system
spec:
  deploymentMode: zero-trust
  dpuDetector:
    disable: true
  provisioningController:
    osInstallTimeout: "90m"
    installInterface:
      installViaRedfish:
        skipDPUNodeDiscovery: true
  overrides:
    # Replace with the IP of the KubeAPI server where DPF control plane is running
    kubernetesAPIServerVIP: "REPLACE_ME"
    # Replace with the port of the KubeAPI server where DPF control plane is running
    # don't quote "" as it should be integer
    kubernetesAPIServerPort: REPLACE_ME
    argoCDNamespace: argocd
  kamajiClusterManager:
    disable: false
  coreDNS:
    # Replace with the resolver that serves the .forge zone, for example the Unbound VIP
    upstreamNameservers: "REPLACE_ME"
  networking:
    highSpeedMTU: 9000
  imagePullSecrets:
    - dpf-pull-secret
```

Field-by-field:

| Field | Meaning |
| --- | --- |
| `deploymentMode: zero-trust` | Required by DPF for Redfish provisioning. DPF treats the mode as immutable once set. |
| `dpuDetector.disable: true` | DPF normally polls hosts to discover new DPUs. NICo disables auto-discovery because DPUs are fed in via `DPUSet` CRs from the orchestrator. |
| `provisioningController.osInstallTimeout: "90m"` | Total budget for the OS install flow per DPU. |
| `provisioningController.installViaRedfish` | Provision DPUs by talking Redfish to the host BMC (vs. PXE-based). |
| `skipDPUNodeDiscovery: true` | Do not auto-detect DPUs as Kubernetes nodes — DPF is told about them explicitly by NICo. |
| `overrides.kubernetesAPIServerVIP` | Replace `REPLACE_ME` with the host-cluster API-server VIP that DPUs should reach. |
| `overrides.kubernetesAPIServerPort` | Host-cluster API-server port (`6443` by default). |
| `overrides.argoCDNamespace` | Namespace where Argo CD is installed. |
| `kamajiClusterManager.disable: false` | Use Kamaji as the DPU control plane. Set it to `true` to use an [existing cluster](#33b-existing-cluster) instead. |
| `staticClusterManager.disable` | Absent above, so the static cluster manager stays off. Add it with `false` to use an [existing cluster](#33b-existing-cluster) as the DPU cluster. |
| `coreDNS.upstreamNameservers` | Resolvers that the DPU cluster CoreDNS forwards to for names outside the cluster domain. The value is a space-separated string. Without it, CoreDNS uses `/etc/resolv.conf` of the host node it runs on, which usually cannot resolve `carbide-pxe.forge` and the other `.forge` names. Set it to the same resolver that DPUs get from DHCP (`nico-dhcp.config.kea.hookParameters.nameservers`). CoreDNS spreads queries across all listed resolvers, so each one must serve the `.forge` zone. |
| `networking.highSpeedMTU: 9000` | Jumbo frames on the high-speed fabric. |
| `imagePullSecrets: dpf-pull-secret` | Pull Secret inserted into every DPUService spawned by the operator. |

To use an existing cluster as the DPU cluster, turn the Kamaji cluster manager off and the static cluster manager on:

```yaml
spec:
  kamajiClusterManager:
    disable: true
  staticClusterManager:
    disable: false
```

### 3.3. `DPUCluster`

The `DPUCluster` CR defines the Kubernetes control plane that DPU nodes will join. DPF runs it on Kamaji (§3.3.a), or uses an existing Kubernetes cluster that the site already runs (§3.3.b). For more information about the available fields and their details, refer to the official DPF guide.

#### 3.3.a. Kamaji cluster

The `interface` and `vip` fields must be customized for the environment.

```yaml
---
apiVersion: provisioning.dpu.nvidia.com/v1alpha1
kind: DPUCluster
metadata:
  name: carbide-dpf-cluster
  namespace: dpf-operator-system
spec:
  type: kamaji
  maxNodes: 1000
  clusterEndpoint:
    keepalived:
      # Controller interface where the Kamaji cluster IP is configured
      interface: "REPLACE_ME"
      # External IP used by the Kamaji cluster that needs to be accessible from the DPUs
      vip: "REPLACE_ME"
      virtualRouterID: 126
      nodeSelector:
        # Confirm this with node. Some env can have this as 'true' also.
        # kubectl get node <node-name> -o jsonpath='{.metadata.labels.node-role\.kubernetes\.io/control-plane}'
        node-role.kubernetes.io/control-plane: ""
```

Field-by-field:

| Field | Meaning |
| --- | --- |
| `type: kamaji` | Use the Kamaji cluster manager; the DPU control plane runs as a Kamaji `TenantControlPlane` in the host cluster. |
| `maxNodes: 1000` | Hard cap on DPU nodes that can join. |
| `clusterEndpoint.keepalived.interface` | Host network interface on which keepalived advertises the VIP. |
| `clusterEndpoint.keepalived.vip` | Floating IP that DPU nodes use to reach their control plane. |
| `clusterEndpoint.keepalived.virtualRouterID: 126` | VRRP ID; **must be unique per host** if multiple keepalived instances run there. |
| `nodeSelector` | Schedule keepalived only on control-plane nodes. |

#### 3.3.b. Existing cluster

A `DPUCluster` of `type: static` uses an existing Kubernetes cluster that meets the requirements below, such as a vCluster instance. DPF creates no control plane or keepalived VIP for it. Deleting the `DPUCluster` leaves the existing cluster running. First, enable the static cluster manager in [DPFOperatorConfig](#32-dpfoperatorconfig).

During upgrades, DPF [checks the DPU kubelet versions against the existing cluster's API server version](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/internal/operator/controllers/dpfoperatorconfig_controller.go#L782-L852).

The existing cluster must meet these requirements:

- The stored kubeconfig contains one cluster and one user with cluster-admin rights. The cluster entry embeds the CA in `certificate-authority-data`. The user entry embeds a token, or both a client certificate and its private key. Setup rejects `tokenFile`, `exec`, and `auth-provider`.
- The DPF operator on the host cluster and the DPUs can reach the API server address in the kubeconfig. DPF generates a `kubeadm join` command with a bootstrap token and the CA public key hash.
- The cluster accepts `kubeadm join` with a bootstrap token. DPF creates the token Secret in `kube-system`.
- The cluster assigns node pod CIDRs from the flannel range that DPF deploys: `10.244.0.0/14`, or `spec.flannel.podCIDR` when the `DPFOperatorConfig` sets it.
- The cluster's own DNS resolves the `.forge` names. DPF serves DNS from the host cluster only for Kamaji clusters, so `coreDNS.upstreamNameservers` (§3.2) does not reach the DPUs here.

If you use `setup.sh`, set `NICO_DPF_EXISTING_CLUSTER_KUBECONFIG` and skip the manual steps below. Setup creates its own Secret and refuses to overwrite one you created manually.

For a manual installation, DPF reads the admin kubeconfig from the `super-admin.conf` key of a Secret in `dpf-operator-system` on the NICo host cluster. Store the DPU cluster's current context with its certificates embedded:

```bash
dpu_kubeconfig=/path/to/dpu-cluster-admin.kubeconfig
host_kubeconfig=/path/to/nico-host.kubeconfig
(
  set +x
  config="$(kubectl config view --kubeconfig "$dpu_kubeconfig" --minify --flatten --raw)" || exit 1
  if [[ -z "$config" ]]; then
    echo "The DPU cluster kubeconfig is empty." >&2
    exit 1
  fi
  printf '%s\n' "$config" | kubectl --kubeconfig "$host_kubeconfig" -n dpf-operator-system \
    create secret generic carbide-dpf-cluster-existing-kubeconfig \
    --from-file=super-admin.conf=/dev/stdin
)
```

After this command succeeds, create the `DPUCluster` on the same NICo host cluster:

```yaml
---
apiVersion: provisioning.dpu.nvidia.com/v1alpha1
kind: DPUCluster
metadata:
  name: carbide-dpf-cluster
  namespace: dpf-operator-system
spec:
  type: static
  maxNodes: 1000
  kubeconfig: carbide-dpf-cluster-existing-kubeconfig
```

Field-by-field:

| Field | Meaning |
| --- | --- |
| `type: static` | Use an existing Kubernetes cluster. DPF reads its admin kubeconfig from the referenced Secret. |
| `maxNodes: 1000` | Maximum number of DPUs that DPF assigns to this cluster. |
| `kubeconfig` | Name of the Secret in `dpf-operator-system` that holds the admin kubeconfig under `super-admin.conf`. DPF does not let you change this name once you set it. |

With `setup.sh`, preflight checks the kubeconfig and probes admin access to the DPU cluster when it can reach the host cluster. A kubeconfig that fails the check stops setup before the probe, even with `--ignore-preflight-errors`, and setup checks it again before it stores it. A denial is an error. If the probe gets no response, preflight issues a warning.

Setup creates the Secret, configures the cluster managers in `DPFOperatorConfig`, and applies the `DPUCluster`. DPF checks API server access from the host cluster. Verify separately that the DPUs can reach the API server. If the `DPUCluster` is still not `Ready` after 300 seconds, setup warns and continues. Run `kubectl describe dpucluster carbide-dpf-cluster -n dpf-operator-system` on the host cluster to inspect its status.

### 3.4. VIP LoadBalancer Service and Endpoints

This step exposes the Kamaji cluster IP to the DPUs. Skip it if the DPUs can already route to the VIP. For an [existing cluster](#33b-existing-cluster), skip this step because setup creates neither a keepalived VIP nor a VIP LoadBalancer Service.

The Service uses a fixed `loadBalancerIP` matching the VIP set in the `DPUCluster` above. Replace the `loadBalancerIP` value before applying.

> Note: It only applies for MetalLB-managed deployments.

```yaml
apiVersion: v1
kind: Service
metadata:
  name: dpu-cluster-vip-loadbalancer
  namespace: dpf-operator-system
  annotations:
    metallb.io/address-pool: 'REPLACE_ME'
spec:
  allocateLoadBalancerNodePorts: true
  loadBalancerIP: "External IP used by the Kamaji cluster"
  ports:
  - port: 80
    targetPort: 80
    protocol: TCP
  type: LoadBalancer
---
apiVersion: v1
kind: Endpoints
metadata:
  name: dpu-cluster-vip-loadbalancer
  namespace: dpf-operator-system
subsets:
- addresses:
  - ip: 192.0.2.10     # dummy/test IP (RFC 5737 range)
  ports:
  - port: 80
```

What this does and why it looks unusual:

- The `Service` is type `LoadBalancer` with a fixed `loadBalancerIP` (the same VIP used by the `DPUCluster` keepalived). The `metallb.io/address-pool: REPLACE_ME` annotation should be updated with a correct pool name. It tells MetalLB to pull the IP from the updated pool defined elsewhere.
- A **manually-created `Endpoints`** object with a single dummy RFC 5737 IP (`192.0.2.10`) is created **with the same name** as the Service. This is a Kubernetes idiom: when an `Endpoints` resource has the same name as a Service that has **no selector**, the kubelet uses those Endpoints verbatim. Putting a dummy IP here means: *"reserve the VIP via MetalLB, but route nothing — keepalived is the actual front-end."*
- Net effect: MetalLB advertises the VIP to the network so external machines (DPUs, BMCs) can reach it, while keepalived handles the actual TCP termination.

If your environment uses a different LoadBalancer mechanism (kube-vip, a cloud-provider LB, etc.), use it to expose the VIP and point the `DPUCluster`'s `keepalived.vip` at the same address.

### 3.5. Enable DPF in the NICo site config

DPF integration is gated on a site-level switch in the carbide-api TOML config
(the file mounted into the `carbide-api` deployment, typically via the
`carbide-api-site-config-files` ConfigMap). Add a `[dpf]` section and set
`enabled = true`:

```toml
[dpf]
enabled = true
docker_image_pull_secret = "nico-pull-secret"
```

`docker_image_pull_secret` is an optional top-level override for the Kubernetes Secret used to pull the NICo (carbide-owned) service images: `dpu_agent`, `dhcp_server`, `fmds`, and `otel`. It is also the fallback pull Secret for BF4 Astra's Weave DHCP agent, Weave flow controller, and Xplane services. The `dts` and `doca_hbn` images are never affected by it; they take a pull secret only from their own per-service config — either `[dpf.services.*]` or a deployment's `[dpf.deployments.<name>.services.*]` override. An extra service's `docker_image_pull_secret` takes precedence over the top-level value.

By default, no service is given a pull secret, so images are pulled from a **public registry**. Provide a pull secret only where a private registry needs it. The top-level override applies to the carbide services and is the fallback for Astra extra services; a service's own `docker_image_pull_secret` configures different credentials when needed.

<Tip>
When referencing a private Secret such as `dpf-pull-secret`, ensure it is configured with a legacy NGC API key for better compatibility.
</Tip>

`[dpf].services.*` sub-tables can additionally override the Helm chart and
container image of each mandatory DPUService that carbide-api deploys
(`dts`, `doca_hbn`, `dpu_agent`, `dhcp_server`, `fmds`, `otel`). All of these
have built-in defaults; override them only when pinning to a non-default
version or registry. Each entry has the same shape:

```toml
[dpf.services.<service>]
name                    = "<logical service name>"
helm_repo_url           = "<helm repository URL>"
helm_chart              = "<helm chart name>"
helm_version            = "<helm chart version>"   # empty → CI default
docker_repo_url         = "<image registry+repo>"
docker_image_tag        = "<image tag>"            # empty → CI default
docker_image_pull_secret = "dpf-pull-secret"       # optional; omit for a public registry
```

`docker_image_pull_secret` is optional per service and defaults to none: omitting
it renders no `imagePullSecrets` for that service (public-registry pulls). Set it to
a Kubernetes image-pull Secret name when the service is served from a private registry.
Use `extra_helm_values` for other chart settings.

#### Deployment-specific extra services

`[dpf.extra_services]` configures services that are not mandatory for every
DPU deployment. Each entry has the same Helm/image fields as a mandatory
service. NICo selects only the entries supported by a deployment type: the
Weave DHCP agent, Weave flow controller, and Xplane are used by BF4 Astra;
they are never deployed for BF3 or generic BF4.

For example, pin the Weave chart and image version for BF4 Astra:

```toml
[dpf.extra_services.doca_weave_dhcp_agent]
helm_repo_url    = "oci://nvcr.io/nvstaging/doca"
helm_chart       = "dpf-weave"
helm_version     = "v26.8.0-a02ded2e-nightly"
docker_repo_url  = "nvcr.io/nvstaging/doca/weave-system"
docker_image_tag = "v26.8.0-a02ded2e-nightly"
```

Supported keys are `doca_weave_dhcp_agent`, `doca_weave_flow_controller`, and
`doca_xplane`. Every entry has built-in defaults, so an entry may override
only the version, repository, or other fields that differ at a site. For a
private image registry, configure the pull Secret for each service that needs
different credentials than the top-level `[dpf].docker_image_pull_secret`:

```toml
[dpf.extra_services.doca_xplane]
docker_image_pull_secret = "site-dpf-image-pull-secret"
```

A deployment can override selected fields from its site-wide extra-service
definition. NICo resolves an extra service as built-in defaults, then the
site-wide `[dpf.extra_services.<service>]` fields, then the deployment-local
fields. For example, this leaves the site-wide image configuration in place
but uses a different Astra chart version:

```toml
[dpf.deployments.bf4_astra.extra_services.doca_weave_dhcp_agent]
helm_version = "v26.9.0"
```

#### Helm value overlays

`extra_helm_values` uses keys from the selected chart's `values.yaml`. NICo merges
them over its generated template values. Deployment-specific
`DPUServiceConfiguration` values take precedence.

Notes:

- Tables merge recursively.
- Nested scalars and arrays replace generated values.
- Omitted keys keep their generated values.

Set the DPU agent machine identity proxy with a key similar to the following:

```toml
[dpf.services.dpu_agent.extra_helm_values.fmds]
sign_proxy_url = "http://dsx-imds.dpf-operator-system.svc.cluster.local:8080"
```

The DPU agent's generated `dhcp_server.service_name`, `fmds.service_name`, and
`hbn.nvue_https_address` are deployment-specific and take precedence over these
template overlays.

#### IPv6 Metadata Transport

Enable IPv6 metadata transport through both the DPU agent and FMDS service
overlays. Deploy agent and FMDS images and charts that include
[IPv6 metadata transport support](https://github.com/dsx-ai-factory/infra-controller/issues/7176)
before setting these values. The following site configuration retains IPv4 and
the standalone FMDS port 80:

```toml
[dpf.services.dpu_agent.extra_helm_values.fmds]
networkingAddresses = ["169.254.169.254/30", "fd00:76b9::254/127"]

[dpf.services.fmds.extra_helm_values]
interfaceCidrV6 = "fd00:76b9::254/127"
restAddress = "[::]:80"
```

Merge these keys into any existing overlays instead of replacing unrelated
settings. The DPU agent chart writes `networkingAddresses` into its configuration
file and supplies `--config-path` automatically. The agent configures HBN's
IPv6 peer at `fd00:76b9::255/127`; the FMDS chart configures the endpoint address
and HTTP listener in the separate FMDS pod. Neither setting substitutes for
the other.

If a deployment defines `[dpf.deployments.<name>.services]`, add both overlays
under that deployment's services instead. The deployment replaces the inherited
service set; omitted fields use built-in defaults, not the site-wide overlays.
Preserve its other service settings when adding these values.

The chart values have the following omission and override behavior:

| Value | Default | Behavior When Supplied |
|---|---|---|
| Agent `fmds.networkingAddresses` | `null`, using the agent's IPv4-only default | Replaces the complete configured list. `[]` writes an empty list instead of using defaults. It does not configure addresses in the FMDS pod or change HBN's existing IPv4 peer. |
| FMDS `interfaceCidrV6` | `null`, omitting the CLI flag | Adds only `fd00:76b9::254/127`. A non-null value overrides `FMDS_INTERFACE_CIDR_V6`; null leaves that environment fallback available. The chart does not set that environment variable. |
| FMDS `restAddress` | `null`, using `0.0.0.0:80` | Overrides the primary listener. `[::]:80` accepts both families on port 80. |
| FMDS `compatibilityRestAddress` | `null`, no additional listener | Adds a separate listener without changing the primary one. Overlapping binds, such as `[::]:80` and `0.0.0.0:80`, prevent startup. |

In DPF, the agent's address list selects the HBN IPv6 peer; it does not assign
addresses inside the FMDS pod. The fixed endpoint requires `/127`. Other IPv6
entries do not select a metadata peer or provide automatic reply routing.
Retain any unrelated settings in the list, but configure the FMDS pod's IPv4
address through its own chart values rather than this agent list. Refer to
[IPv6 Metadata Transport](../dpu-management/dpu-lifecycle-management.md#ipv6-metadata-transport)
for the packet path, listener, and network prerequisites.

Restart Core after changing the site configuration, following
[Start carbide-api to Create the DPF Initialization Objects](#4-start-carbide-api-to-create-the-dpf-initialization-objects).
Apply both service updates through the normal
[DPUService Rollout Gating](#dpuservice-rollout-gating) procedure and confirm that
the affected pods restart. If you selected an `OnDelete` update strategy,
replace the affected pods through that rollout procedure. The services do not
activate atomically: confirm that HBN has applied the peer and FMDS is serving
before directing guest requests to IPv6. A listener, address, or duplicate address
detection failure prevents standalone FMDS startup. Investigate startup errors
and repair persistent failures, including duplicate addresses.
Removing values does not remove addresses already assigned to an existing
interface. From the attached guest, query the standalone endpoint after application:

```bash
curl --noproxy '*' -fsS 'http://[fd00:76b9::254]:80/latest/meta-data/hostname'
```

The response must contain the instance's hostname. Pod readiness alone does not
prove that the guest-to-HBN-to-FMDS path works.

#### DPU LLDP sidecar

The DPU agent chart also runs `nico-lldp-sidecar` from the resolved DPU agent
image. The sidecar executes the DPU host's `lldpcli`, atomically publishes its
LLDP-MED output at `/data/lldp`, and shares that directory with
`nico-dpu-agent`. A successful snapshot is refreshed every 120 seconds and a
failed collection is retried after 30 seconds. Snapshots are retained for ten
minutes and the last successful file is kept after a failure, but the agent
rejects snapshots older than five minutes.

The defaults request 10 millicores of CPU and 64 MiB of memory and limit the
container to 250 millicores and 128 MiB. Override them through the DPU agent
chart overlay when required:

```toml
[dpf.services.dpu_agent.extra_helm_values.lldpSidecar.resources.requests]
cpu = "20m"
memory = "96Mi"

[dpf.services.dpu_agent.extra_helm_values.lldpSidecar.resources.limits]
cpu = "500m"
memory = "192Mi"
```

The sidecar mounts the host `/run`, `/usr/sbin`, and `/lib` paths read-only and
the host `/sys` path read-only at `/host-sys`. Its security context drops all
Linux capabilities and adds only `DAC_OVERRIDE`; it permits privilege
escalation. These mounts and permissions are part of the collection design. Do
not broaden them as a workaround for a collection failure without first
checking the sidecar logs and the host `lldpd` service.

The OpenTelemetry configuration collects this container's pod logs with
`systemd.unit=nico-lldp-sidecar`. Keep its image aligned with
`nico-dpu-agent`, because the snapshot is an internal interface between those
two containers. Refer to
[DPU LLDP Collection](../dpu-management/dpu_configuration.md#dpu-lldp-collection)
for the native-agent comparison and freshness behavior.

#### Per-deployment configuration (`[dpf.deployments.*]`)

Each DPU generation is provisioned by its own `DPUDeployment`, configured under
`[dpf.deployments.<name>]`. **BF3** is always present with built-in defaults;
**BF4 (generic)** and **BF4 Astra** are opt-in and are activated by
`[dpf.deployments.bf4_generic]` and `[dpf.deployments.bf4_astra]`,
respectively. Active deployments run side-by-side, each with its own flavor
resource and `DPUDeployment`: BF3 and generic BF4 use `DPUFlavor`, while Astra
uses `DPUFlavorTemplate`. BF3 uses a BFB URL (`bfb_url`), while BF4 uses a
`[bluefield_software]` block instead of a BFB.

Every active deployment must have a **unique** `deployment_name`, `flavor_name`,
and `node_label_key`; carbide-api validates this at startup and refuses to start
if any deployments collide.

#### BF4 Astra Spectrum-X runtime ConfigMap

BF4 Astra requires a `ra2.2-runtime` ConfigMap in the DPF operator namespace
(normally `dpf-operator-system`) containing an `RA2.2-runtime.yaml` key.
Create it before enabling `[dpf.deployments.bf4_astra]`.

```toml
# BF3 is present by default. Override only if any change is needed.
[dpf.deployments.bf3]
bfb_url         = "https://content.mellanox.com/BlueField/BFBs/Ubuntu24.04/bf-bundle-3.6.1-20_26.11_ubuntu-24.04_64k_prod.bfb"
flavor_name     = "carbide-dpu-flavor"
deployment_name = "nico-deployment-v2"
node_label_key  = "carbide.nvidia.com/controlled.node.v2"

# BF4 generic is opt-in. Add this table to provision BF4 DPUs via a second
# DPUDeployment alongside BF3. All identifiers must differ from BF3's.
[dpf.deployments.bf4_generic]
# NOTE: bfb_url must NOT be set here. BF4 uses bluefield_software instead.
flavor_name    = "dpu-flavor-bf4" 
deployment_name = "dpu-deployment-bf4"
node_label_key  = "carbide.nvidia.com/controlled.node.bf4"
 
[dpf.deployments.bf4_generic.bluefield_software]
# Shared across all PSIDs
os_iso = "https://artifacts.example.com/bfb.3.3.x.iso"
 
# PSID -> PLDM firmware bundle URLs. Include one entry for each DPU model.
[dpf.deployments.bf4_generic.bluefield_software.pldm_fw_bundle]
"MT_000000xxxx" = "https://artifacts.example.com/bf4/mt_000000xxxx.pldm"
```

Per-deployment field reference:

| TOML key | Required | Default (bf3) | Meaning |
| --- | :---: | --- | --- |
| `bfb_url` | BF3 when the deployment block is written | BF3 bf-bundle URL only when the complete BF3 block is omitted | BlueField firmware bundle (BFB) used to provision the DPU. A written BF3 block must supply a site-qualified URL. Mutually exclusive with `bluefield_software`. |
| `bluefield_software.os_iso` | BF4 only | — | OS ISO URL used by BF4 deployments in place of a BFB. Required when `bluefield_software` is set. |
| `bluefield_software.pldm_fw_bundle` | BF4 only | — | Non-empty map of PSID → PLDM firmware bundle URL. Include one entry for each DPU model served by the deployment. |
| `flavor_name` | yes | `carbide-dpu-flavor` | Base name for the generated `DPUFlavor` (BF3/generic BF4) or `DPUFlavorTemplate` (Astra) CR. |
| `deployment_name` | yes | `nico-deployment-v2` | `DPUDeployment` CR name. |
| `node_label_key` | yes | `carbide.nvidia.com/controlled.node.v2` | Node-selector label key applied to this deployment's DPUNodes. |
| `max_sf_per_pf` | no | `126` | Operator-declared scalable function (SF) ceiling per parent physical function (PF). Must be positive where it applies. BF3 and generic BF4 apply it only with a positive `service_vpc_slot_count`. BF4 Astra applies it to its inventory-derived pool when slots, independent headroom, or additional direct SF demand are positive. BF3 GB200 uses its fixed 128-SF profile instead. A generated SF pool above the ceiling fails startup before NICo writes DPF resources. Earlier startup steps can already have committed database changes from the configuration, such as resource pool definitions, route servers, and site prefixes. The per-PF base address register (BAR) allocation is the pool multiplied by 1 MiB per SF on BF3 or 16 MiB per SF on both BF4 profiles. The ceiling does not establish hardware qualification. |
| `service_vpc_enabled_address_families` | no | `[]` | Service VPC address families (`ipv4`, `ipv6`) whose Container Network Interface (CNI) runtime and shared NetworkAttachmentDefinition (NAD) are installed and qualified for this deployment. Duplicate or unknown values fail startup parsing. A nonempty list requires a positive `service_vpc_slot_count`. [Service VPC and additional SF capacity](#service-vpc-and-additional-sf-capacity) describes scope and activation. |
| `services` | no | inherit `[dpf.services]` | Optional per-deployment mandatory-services override (see below). |
| `extra_services` | no | none | Optional deployment-local field overrides for extra services. Only extras supported by this deployment type are used. |
| `enable_delay_host_init` | no | `false` | When enabled, delay host initialization until the DPU's `DPUServiceCriticalPodsReady` condition is true. |

For a BF4 host, NICo selects the Astra deployment when any Expected Machine `interfaces` entry has `nic_type` set to exactly `"CX9"` (case-sensitive), and generic BF4 otherwise. Changing an existing DPF-ingested BF4 host between generic BF4 and Astra is [unsupported](../provisioning/expected-machine-interfaces.md#change-bf4-deployment-class), even when the Service VPC address family lists are empty. Preserve whether the host's declaration has such an entry. Managed-host reset does not reconcile Astra NIC hardware configuration or persisted Astra DPA interfaces. Ordinary DPU reprovisioning does not migrate BF4 DPUNode deployment labels.

##### Service VPC and additional SF capacity

Follow [Service VPCs](dpu_extension_service.md#service-vpcs) before applying positive counts or enabling family admission. Count changes require DPU reprovisioning even when the flavor hash is unchanged, because reservations can consume a fixed pool without changing the flavor. Slot changes also require HBN and DHCP redeployment. Astra requires explicit `DPUFlavorTemplate` reprovisioning and installed-inventory verification because NICo does not detect template-only drift.

Three global `[dpu_config]` fields reserve Service VPC capacity for BF3, BF3 GB200, generic BF4, and BF4 Astra:

- `service_vpc_slot_count` (`S`, default `0`) provisions one HBN SF, one DHCP SF, an isolated `br-svc-<index>` bridge, and fixed HBN patch and chain references per slot. HBN interfaces are named `iface_svc_<index>` and populate HBN's `DPUServiceConfiguration`, startup YAML, and `nvidia.com/bf_sf` request. DHCP listeners are named `d_iface_svc_<index>` and use SF NADs with IP address management (IPAM) disabled, at MTU 9000. Base HBN demand plus slots must not exceed 32. A positive count requires `tenant_prefix_overlap_enabled = false` and an unset `site_global_vpc_vni`, even when DPF is disabled.
- `max_active_service_vpc_interfaces_per_dpu` (`A_max`, default `0`) reserves one SF per active or terminating Service VPC interface, including services sharing a VPC slot. A positive value requires slots. Positive slots with zero Service VPC interface capacity can provision dormant infrastructure.
- `additional_managed_sf` (`X`, default `0`) reserves independent SF headroom without generating interfaces.

NICo counts fixed slot demand as `2*S` and adds `A_max` and `X` exactly once. Without intercept topology, BF3 and generic BF4 commitments must fit their unchanged `pf_total_sf_reserved` pool. With intercept topology, that setting is additional reserve. BF3 GB200 always emits its fixed 128-SF profile, so its commitment must fit 128 SFs. Without intercept topology, that commitment must also fit `pf_total_sf_reserved`. With intercept topology and a positive `S`, `A_max`, or `X`, the commitment plus `pf_total_sf_reserved` must fit 128 SFs. BF3 and BF3 GB200 allocate a 1 MiB BAR per SF, and both BF4 profiles allocate 16 MiB per SF on each parent PF.

Astra derives its base commitment from the effective interface inventory plus its fixed Weave allocation and headroom. It ignores `pf_total_sf_reserved` and adds `2*S + A_max + X` to that base, plus any additional direct SF demand. The base is 40 SFs without intercept topology or `17 + 2V` with one configured PF and `V` VF entries selected by the configured intercept-bridging inventory. Its full pool must fit `dpf.deployments.bf4_astra.max_sf_per_pf` whenever slots, independent headroom, or additional direct SF demand are positive. Omission retains the default ceiling of 126. Qualify that effective ceiling and its SF and BAR envelope for the exact Astra platform and firmware, or configure a different qualified ceiling. Complete SF and BAR qualification before deploying positive slots, interface reservations, independent headroom, or additional direct SF demand, even with an empty Astra family list. NICo checks calculated capacity against the ceiling but does not verify hardware qualification. A default or generated resource is not hardware qualification. Fixed slot DHCP listeners remain included in `2*S`. Other direct consumers of declared local SF NADs outside service chains are supported and add one SF each.

BF3, generic BF4, and BF4 Astra each declare installed, qualified CNI and NAD support through their own `service_vpc_enabled_address_families` list. BF3 GB200 inherits the BF3 declaration. Omission or `[]` enables no family for the deployment (and for BF3, its GB200 derivative), so NICo rejects new Service VPC activation on its DPUs. A family enabled on any configured deployment, including BF4 Astra, enables the global dormant registration resources for that family. IPv4 and IPv6 registrations are both implemented. A new registration stays in `Creating` while no configured deployment enables its family. After a deployment enables the family, the registration also stays in `Creating` while DPF API requests fail with errors that NICo retries, such as missing permissions or an unreachable API server. The `Lifecycle Reason` field of `extension-service show` names the step that is waiting. Activation validates each target DPU's own deployment declaration using persisted inventory and performs no synchronous Kubernetes capability query. Activation also requires every participating host VPC and Service VPC to be live and use FNN virtualization. A deleted or non-FNN VPC is rejected with `FAILED_PRECONDITION`. Astra requires `deployment_scoped_service_interfaces=true`.

The family setting does not create, inspect, or delete the shared NAD resources `dpf-operator-system/nico-service-vpc-ipv4` and `dpf-operator-system/nico-service-vpc-ipv6`. Enable them through the stable `nico-service-vpc` platform release, as described in [Install and Verify the IPv4 Runtime](dpu_extension_service.md#install-and-verify-the-ipv4-runtime). Before declaring IPv4, complete the [raw NAD and CNI enablement checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#rollout). Verify compatible Open vSwitch (OVS) and DHCP binaries, the installed raw NAD, DHCP CNI DaemonSet readiness, and the daemon socket on every eligible DPU node. Before declaring IPv6, follow the [IPv6 Service VPC procedure](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) for runtime installation, canary admission, qualification, and rollback.

Core reads these settings at startup. Releases that do not include the [Astra Service VPC parity change](https://github.com/dsx-ai-factory/infra-controller/issues/9760), including v2.4.1 and the v2.5.0 release candidates, ignore the global slot and SF values for BF4 Astra. When you upgrade from such a release with nonzero values already configured, Astra starts consuming them, so treat that upgrade as a provisioning change even if the TOML is unchanged. Drain affected instances before changing slots, SF reservations, or direct SF demand, then reprovision their DPUs and redeploy HBN and DHCP as their changed configurations require. Astra uses `DPUFlavorTemplate` and requires explicit reprovisioning because NICo does not detect template-only drift. With `service_vpc_slot_count=0`, `max_active_service_vpc_interfaces_per_dpu=0`, `additional_managed_sf=0`, and no additional direct SF consumers, Astra retains its existing template and hash. Complete the deployment-scoped `ServiceInterface` migration before activation. Its finalizers must finish before NICo publishes replacement interfaces, services, and deployments.

For existing Astra DPUs that lack newly configured slot bridges, complete the following hold procedure before any Core replica publishes slot-bearing resources. Finish or stop initialization by every Core replica running the previous release, and keep those replicas from starting or restarting until reprovisioning and verification are complete. Core startup reapplies the HBN and DHCP configurations and the Astra `DPUDeployment` flavor-template reference even with synchronization disabled, so verify that those resources carry the incoming configuration before reprovisioning and again during final verification. Complete or recover every Astra provisioning or reprovisioning operation that already uses the previous template. Provisioning releases its own holds regardless of `dpu_service_sync_enabled`, so a resumed operation can release them before the new slot bridges exist. If publication already overlapped such an operation, keep the host unavailable for allocation, then recover or explicitly reprovision it against the new template and verify its installed inventory before returning it to service.

Set `dpf.dpu_service_sync_enabled=false` (default `true`) on every running Core replica, including replicas running the previous release, and restart them, or stop every replica still using `true`. Start incoming replicas with synchronization disabled too. The setting pauses background service synchronization across deployments. Deliberate provisioning still releases its own required holds. Keep synchronization disabled through explicit reprovisioning and verification of installed inventory, mandatory service convergence, and DHCP listener binding, then restore the intended setting and restart every replica. Otherwise, NICo can release the service-update hold of an unassigned `Ready` host before its new slot bridges exist. With DPF v30.0.0, the OVS CNI plugin then rejects CNI ADD for replacement DHCP pods because the target bridge does not exist. Empty family lists and absent attachments do not prevent that failure. The missing-slot-bridge risk is absent with zero configured slots.

Before publishing positive Astra slot inventory, configure the DPU agent to use compatible DHCP gRPC control, even with an empty Astra family list. The [DHCP rollout checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#rollout) describe transport prerequisites and DPU-local verification of listener binding after reprovisioning.

With DHCP gRPC control, the first populated Astra slot inventory can replace the whole DHCP listener generation, including host listeners. Core replicas of different releases, one with Astra Service VPC support and one without, can repeat those replacements through alternating empty and populated inventories even with identical TOML. Prefer a non-overlapping Core cutover: stop every replica of the earlier release before starting any replica of the new release.

Before deploying positive Astra `S`, `A_max`, or `X`, record and qualify the exact DPF and CRD version, DPU model, firmware, OS, HBN and Weave versions, `S`, `A_max`, `X`, calculated SF count, effective `max_sf_per_pf`, per-SF and total qualified BAR envelope, and template revision.

NICo generates each slot's OVS bridge setup and applies an IPAM-disabled `DPUServiceNAD` for its DHCP listener. Networked DPF Helm registrations reconcile `DPUService`, `DPUServiceInterface`, and `DPUServiceChain` resources. When NICo admits an Instance attachment, it assigns each Service VPC interface a fixed slot on its DPU, reusing the slot already assigned to the same VPC on that DPU.

Keep Astra's family list empty on every Core replica while applying slot and reservation settings, completing scoped-interface cleanup, and explicitly reprovisioning affected DPUs. Verify installed inventory before enabling Astra IPv4. Keep registration writes paused until every replica uses the same configuration and registration reconciliation converges.

Before enabling Astra IPv4, record its raw NAD identity and configuration, CNI plugin versions, DHCP daemon and socket contract, and 9000-byte MTU. Exercise fixed-slot creation, reprovisioning, CNI ADD and DEL, local DHCP, HBN traffic, controller restart, finalizer cleanup, and rollback on authorized Astra hardware. Generic BF4 qualification does not qualify Astra. The [Core configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#dpuconfig) describes the shared capacity and rollout contracts.

Before rolling back to a release without Astra Service VPC support, clear Astra's family list and restart every Core replica to stop new activation without reducing slots or reservations. Detach affected services and confirm Service VPC interface and DPF cleanup while the current Core release still runs. A release without Astra Service VPC support rejects a nonempty Astra family list. The v2.5.0 release candidates also advertise zero Astra slots, so a retained active routed Astra Service VPC interface can fail the whole DPU network configuration RPC (`GetManagedHostNetworkConfig`) for that DPU. Release v2.4.1 instead returns no slot inventory and an empty Service VPC interface list, so the retained interface does not fail the RPC but is omitted from the response. After cleanup, roll back the Core binary and restart every replica with Astra's family list empty and the qualified provisioning configuration of the earlier release. Then explicitly reprovision affected DPUs. Preserve shared NAD and CNI runtime resources while other deployments have consumers. Follow the [runtime disablement and downgrade procedure](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#disablement-and-downgrade) before removing those resources.

Service VPC interface cleanup before the binary rollback does not include Astra's fixed slot `DPUServiceInterface` parents or slot NADs. Retain those fixed resources through DPU reprovisioning. NICo does not prune obsolete fixed slot resources. After every affected DPU has stopped using them, remove only the obsolete Astra slot resources, wait for finalizers, and verify dependent child deletion.

The following partial configuration reserves five slots, capacity for five Service VPC interfaces per DPU, and two independent SFs. The SF counts assume the default 16-VF inventory, no intercept topology, the default `dpf.dhcp_on_all_static_vfs = false`, and no additional direct SF consumers:

- BF4 Astra needs 57 SFs, within its default ceiling of 126. Qualify its SF and BAR envelope before deploying these positive settings, even with no enabled Astra family.
- BF3 and BF3 GB200 need a `pf_total_sf_reserved` pool of at least 44 SFs. The BF3 deployment is configured by default, so this requirement applies even without BF3 hardware.
- Generic BF4, when configured, needs 45 SFs, so the example sets the pool to 45. The default pool of 30 fails startup.

```toml
[dpu_config]
service_vpc_slot_count = 5
max_active_service_vpc_interfaces_per_dpu = 5
additional_managed_sf = 2

[dpf]
pf_total_sf_reserved = 45
```

Core reads Service VPC family and slot settings only at startup. Before you change enabled families or the slot inventory, pause requests that create or update extension-service registrations. Wait for in-flight creates and updates for already enabled families to finish. You do not need to wait for declarations that remain in `Creating` only because their family is disabled. Restarting with the family enabled resumes those declarations.

Before reducing `service_vpc_slot_count`, detach affected Service VPC attachments and observe Service VPC interface cleanup. Retain obsolete fixed `DPUServiceInterface` parents and slot NADs until every affected DPU has stopped using them. Then remove the obsolete resources, wait for finalizers, and verify dependent child deletion. A `service_vpc_slot_count` change converges after every Core replica uses the new inventory. During a rolling restart, `Ready` reconciliation on replicas with different inventories can repeatedly create and remove registration `DPUServiceInterface` and `DPUServiceChain` resources. Use a non-overlapping restart to avoid this churn. If you use a rolling restart, keep registration writes paused until every replica uses the same configuration and reconciliation has converged.

#### Per-Deployment Services Override

By default every deployment inherits the top-level `[dpf.services]` mandatory services. A deployment can pin its own versions by adding a `[dpf.deployments.<name>.services]` block with the same six sub-tables as `[dpf.services]` (`dts`, `doca_hbn`, `dpu_agent`, `dhcp_server`, `fmds`, `otel`). This override **replaces** the inherited set for that deployment. Any service sub-table you omit falls back to its **built-in default**, *not* to the top-level `[dpf.services]` value. Fields omitted from a configured service also use that service's built-in defaults. The top-level `docker_image_pull_secret` still overrides every resolved mandatory service except `dts` and `doca_hbn`. It is a fallback rather than an override for resolved Astra extra services.

```toml
# Pin HBN for this deployment while keeping the other services on defaults.
[dpf.deployments.bf4_generic.services.doca_hbn]
name                     = "doca-hbn"
helm_repo_url            = "https://helm.ngc.nvidia.com/nvidia/doca"
helm_chart               = "doca-hbn"
helm_version             = "3.6.1"
docker_repo_url          = "nvcr.io/nvidia/doca/doca_hbn"
docker_image_tag         = "3.6.1-doca3.6.1"
```

BF4 Astra includes three built-in deployment-specific services. Configure their
site-wide definitions under `[dpf.extra_services]`; a deployment-local
`extra_services` entry remains available when one Astra deployment needs a
different field value:

- `doca_weave_dhcp_agent`
- `doca_weave_flow_controller`
- `doca_xplane`

To pin a different chart/image for development without rebuilding NICo, provide
only the fields that differ from the site-wide service definition:

```toml
[dpf.deployments.bf4_astra.extra_services.doca_weave_dhcp_agent]
helm_version = "1.0"
# Optional; omit when the registry needs no Kubernetes pull secret.
docker_image_pull_secret = "private-doca-pull-secret"

[dpf.deployments.bf4_astra.extra_services.doca_weave_flow_controller]
docker_image_tag = "3.2.1-doca3.2.1"
```

If your environment routes DPU image pulls through an HTTPS forward proxy (Option B
from section 1.3), add a `[dpf.proxy]` table:

```toml
[dpf.proxy]
https_proxy = "socks5://<proxy-host>:<port>"
no_proxy = ["10.0.0.0/8", "192.168.0.0/16", "localhost", ".cluster.local"]
```

When set, NICo embeds a systemd drop-in
(`/etc/systemd/system/containerd.service.d/socks-proxy.conf`) into the `DPUFlavor`
spec so that containerd on every DPU routes outbound HTTPS traffic through the proxy.
The proxy is part of the flavor spec — changing or adding `[dpf.proxy]` produces a
new flavor name (hash-derived) and triggers a full DPU reprovisioning. Set it before
the first NICo startup with DPF enabled if possible.

If the site runs a container registry that mirrors or caches the external registries,
add one `[[dpf.registry_mirrors]]` table per upstream registry so that containerd on
every DPU pulls that registry's images from the mirror first:

```toml
[[dpf.registry_mirrors]]
upstream = "nvcr.io"
mirror = "https://registry.example.com/v2/nvcr-cache"
override_path = true
```

For each entry NICo embeds a containerd host configuration file,
`/etc/containerd/certs.d/<upstream>/hosts.toml`, into the `DPUFlavor` spec. The entry
above renders as:

```toml
[host."https://registry.example.com/v2/nvcr-cache"]
  capabilities = ["pull", "resolve"]
  override_path = true
```

Each mirror entry supports the following fields:

- `upstream` is the registry host exactly as it appears in image references, with the
  port when the references carry one. It names the directory, so it must be a plain
  `host[:port]`, and it may appear in only one entry. Docker Hub is `docker.io`, the
  name containerd looks it up under, not `registry-1.docker.io` or `index.docker.io`.
  containerd's `_default` directory, a mirror for every registry, is not supported.
- `mirror` is the `http://` or `https://` URL of the mirror, without userinfo, a query,
  or a fragment. containerd appends `/v2` to it unless the path already ends in `/v2`.
  Set `override_path = true` when the mirror serves the upstream under a path prefix,
  and give the complete API root in `mirror`, as above. A trailing slash is dropped.
- `server` sets the fallback registry URL. When it is omitted, containerd falls back to
  the upstream registry itself, so an image the mirror cannot serve is still pulled
  from the upstream.
- `ca_pem` holds the PEM certificates that sign the mirror's TLS certificate. NICo
  writes them to `/etc/containerd/certs.d/<upstream>/ca.crt` and names that file in
  `hosts.toml`. Omit it when the certificate chains to a CA in the DPU's system trust
  store. It must contain at least one PEM certificate, and every certificate in the
  bundle must parse. containerd fails every pull for that upstream, the fallback
  included, when it cannot load the file.
- `dial_timeout` is the longest time containerd waits for a connection to the mirror
  before it moves on to the fallback. It is a positive whole number of seconds or
  milliseconds with at most six digits, such as `5s` or `500ms`. When it is omitted,
  containerd waits 30 seconds. The key takes effect from containerd 2.1; earlier
  versions ignore it.

NICo rejects an entry that breaks these rules at startup, before it writes any DPF
resource.

NICo writes the files but does not change containerd's own configuration. containerd
reads them only when its registry `config_path` includes `/etc/containerd/certs.d`.
That is the default from containerd 2.2; earlier versions need it set in the
containerd configuration the BFB ships (bf-bundle 3.4.1 sets it). To check, look for
the registry `config_path` in `containerd config dump` on a provisioned DPU. Pass the
configuration file containerd runs with, for example
`containerd --config /etc/containerd/config-mlnx.toml config dump`: without it the
command prints containerd's built-in defaults, not the running configuration. Where
`config_path` is neither set nor defaulted, the files are ignored and every pull goes
to the upstream registry as before.

For each image pull, containerd tries the mirror first for the tag, each manifest,
and each layer. It moves on to the upstream registry at once when the mirror refuses
the connection, answers with an error, or presents a certificate the DPU does not
trust. A mirror address that silently drops packets is different: every request then
waits for containerd's connection timeout (30 seconds) before it falls back, so pulls
still succeed but take minutes. Give the mirror an address that answers or refuses
quickly while the mirror is down, or set `dial_timeout` to a few seconds so that each
request gives up sooner.

Image references and pull secrets stay as they are. containerd offers the pull secret
of the upstream registry to any host in `hosts.toml` that asks for credentials, so a
mirror is trusted with those credentials: use an `https://` mirror that the site
controls. A mirror that serves the mirrored repositories anonymously is never sent
them.

When `[dpf.proxy]` is also set, list the mirror's host or network in `no_proxy`;
otherwise containerd connects to an `https://` mirror through the proxy.

Like the proxy, the mirrors are part of the flavor spec: adding, changing, or removing
an entry produces a new flavor name and triggers a full DPU reprovisioning. The order
of the entries does not matter. Set them before the first NICo startup with DPF
enabled if possible.

BF4 Astra is the exception. It uses a `DPUFlavorTemplate`, and NICo cannot yet tell
that a provisioned Astra DPU was rendered from an older template, so a change to the
mirrors (or to `[dpf.proxy]`) reaches an Astra DPU only when it is next reprovisioned.

`extra_bfcfg_parameters` sets additional `bf.cfg` parameters on every DPU, most commonly
a login password for the DPU's `ubuntu` user:

```toml
[dpf]
extra_bfcfg_parameters = ["ubuntu_PASSWORD='$6$sa.lt$ha.sh'"]
```

Each string is appended verbatim to the `bfcfgParameters` of every deployment's
`DPUFlavor`. NICo does not interpret or quote them, so the shell quoting `bf.cfg`
requires is yours to supply: the BFB installer sources `bf.cfg` as a shell script, so a
crypt(3) hash must be single-quoted or its `$` sections are expanded. Generate the hash
with `openssl passwd -6`, never a plaintext password.

The one value that cannot be passed through is the Go template opening delimiter,
`{{`. BF4 Astra ships its flavor as a `DPUFlavorTemplate` whose body DPF renders as a
Go template, so a `{{` there would be interpreted rather than reach `bf.cfg`. A
parameter containing it is rejected at startup for every deployment type, so the same
configuration stays valid across all of them. A lone `}}` is unaffected.

Parameters that apply to one DPU generation but not the others go on that deployment
instead. Each `[dpf.deployments.<name>]` entry owns exactly one `DPUFlavor`, so a
per-deployment list is a per-flavor list:

```toml
[dpf.deployments.bf4_generic]
extra_bfcfg_parameters = ["SOME_BF4_ONLY_PARAMETER=1"]
```

A deployment's list **appends to** the site-wide one rather than replacing it — unlike
`[dpf.deployments.<name>.services]`, which replaces `[dpf.services]`. Site-wide entries
come first, followed by the deployment's own. A site-wide password therefore stays
declared once even for a deployment that adds parameters of its own, and only deployments
whose resolved list changed are reprovisioned.

> **Warning:** Changing, adding, reordering, or removing an entry generates a new
> `DPUFlavor` and reprovisions that deployment's DPUs. Because `bf.cfg` is applied at
> install time, that reprovision is also the only way a changed value reaches DPUs that
> are already installed.

These values are stored in the `DPUFlavor` CR in plain text, readable by anything that can
read `dpuflavors` in `dpf-operator-system`; a `$6$` hash is not plaintext, but it is
offline-crackable, so treat it as site-sensitive.

Field reference (all under `[dpf]`):

| TOML key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `enabled` | bool | `true` | Controls site-wide DPF initialization. Set `false` to disable DPF for the site. |
| `enable_pci_switch_emulation` | bool | `false` | Set `PCI_SWITCH_EMULATION_ENABLE=1` in provisioning nvconfig for all deployments, including BF3 GB200 and the Astra flavor template, to enable PCI switch emulation for DPU-emulated storage such as DOCA SNAP. Omitted or `false` leaves the parameter unset; it does not explicitly disable firmware emulation. |
| `docker_image_pull_secret` | string (optional) | none | Top-level override for the image-pull Secret of the carbide services (`dpu_agent`, `dhcp_server`, `fmds`, `otel`) and fallback for Astra extra services (Weave DHCP, Weave flow controller, Xplane); never applied to `dts`/`doca_hbn`. An extra service's own secret takes precedence. Unset by default: services pull from a public registry (no `imagePullSecrets`) unless a secret is given here or per-service. |
| `dpu_agent_bootstrap_ca` | tagged table | `source = "legacy_download"` | Selects legacy download or mounted-object bootstrap trust for the DPU agent. |
| `services.<svc>` | table | per-service defaults | Helm/image overrides for each mandatory DPUService. |
| `deployments.bf3` | table | BF3 defaults | BF3 DPUDeployment config; always active. |
| `deployments.bf4_generic` | table | — | BF4 (generic) DPUDeployment config; opt-in, active only when present. |
| `deployments.bf4_astra` | table | — | BF4 Astra DPUDeployment config; opt-in, active only when present. |
| `deployments.<name>.services.<svc>` | table | inherit `[dpf.services]` | Optional per-deployment mandatory-service override. |
| `extra_services.<svc>` | table | per-service defaults | Site-wide Helm/image overrides for deployment-specific services. Only services supported by the deployment type are rendered. |
| `deployments.<name>.extra_services.<svc>` | table | none | Deployment-local field overrides for one deployment-specific service. Supported keys are `doca_weave_dhcp_agent`, `doca_weave_flow_controller`, and `doca_xplane`; unsupported services are ignored for that deployment type. |
| `proxy.https_proxy` | string | — | HTTPS proxy URL for DPU image pulls (see section 3.5). |
| `proxy.no_proxy` | list of strings | `[]` | Hosts/CIDRs that must bypass the proxy. |
| `registry_mirrors` | list of tables | `[]` | Containerd registry mirrors for DPU image pulls, one entry per upstream registry (see section 3.5). Adding, changing, or removing an entry renames the flavor and reprovisions BF3 and generic BF4 DPUs. For BF4 Astra, changes reach existing DPUs on their next reprovision. |
| `registry_mirrors[].upstream` | string | required | Registry host as it appears in image references, `host[:port]`. Docker Hub is `docker.io`. |
| `registry_mirrors[].mirror` | string | required | `http://` or `https://` URL of the mirror, without userinfo, query, or fragment. |
| `registry_mirrors[].override_path` | bool | `false` | Use the path of `mirror` as the registry API root instead of appending `/v2`. |
| `registry_mirrors[].server` | string (optional) | the upstream registry | Fallback registry URL. |
| `registry_mirrors[].ca_pem` | string (optional) | system trust store | PEM certificate bundle that signs the mirror's TLS certificate. At least one certificate is required, and every certificate must parse. |
| `registry_mirrors[].dial_timeout` | string (optional) | 30 seconds | Maximum wait for a connection to the mirror before fallback. A positive whole number of seconds or milliseconds with at most six digits, such as `5s` or `500ms`. Requires containerd 2.1 or later. |
| `extra_bfcfg_parameters` | list of strings | `[]` | `bf.cfg` lines appended verbatim to every deployment's `DPUFlavor` `bfcfgParameters`. Not interpreted or quoted by NICo; entries containing `{{` are rejected at startup. Changing the list renames every flavor and reprovisions the site's DPUs. |
| `deployments.<name>.extra_bfcfg_parameters` | list of strings | `[]` | `bf.cfg` lines for this deployment's `DPUFlavor` only. Appends to the site-wide `extra_bfcfg_parameters`; does not replace it. |

Notes:

- The DPF operator namespace (`dpf-operator-system`) and the kubeconfig used
  to talk to the host cluster are **not** configured here — carbide-api uses
  its in-cluster ServiceAccount and the fixed `dpf-operator-system` namespace.

#### PCI switch emulation for DPU-emulated storage

Enable PCI switch emulation in the existing `site-config.toml` section:

```toml
[dpf]
enabled = true
enable_pci_switch_emulation = true
```

Restart the NICo API to generate the updated flavors. DPF applies the nvconfig
parameter during DPU provisioning. Changing this setting changes flavor hashes
and makes existing BF3 and generic BF4 DPUs eligible for reprovisioning through
the normal update flow. Astra template changes apply on provisioning; NICo does
not detect template-only drift, so explicitly reprovision existing Astra DPUs to
apply the setting. The setting applies to every deployment and has no
per-deployment override.

#### DPUService rollout gating

The DPUService rollout gate holds `DPUDeployment`-owned DPUService and service-chain revisions with `upgradePolicy.applyNodeEffect=true`, including new Helm chart or container image versions and interface configuration changes, so a declared change does not reach a DPU immediately. NICo configures these updates as **disruptive**, which parks each affected DPU in the `NodeEffect` phase behind a DPF maintenance hold. Service synchronization lifts the hold only after the DPU currency check passes, while DPU provisioning releases its own hold without that check. The check requires a reconciled `DPUDeployment` and compares it with the DPU's provisioning source and flavor references. For a BFB source, it compares the installed image that `DPU.status.bfbFile` reports. For a `BlueFieldSoftware` source, it compares the `DPU.spec.blueFieldSoftware` reference, so a passing check does not confirm the installed BlueField software. It also compares `DPU.spec.dpuFlavor` with the deployment's `DPUFlavor`, except for Astra, which uses `DPUFlavorTemplate`.

Setting `dpu_service_sync_enabled=false` does not pause detached Service VPC registration reconciliation or reconciliation of the shared `nico-service-vpc` platform release.

The hold exists because a DPU still waiting to be reprovisioned is about to have
its OS replaced, and the services paired with the new OS are not necessarily the
services the current one can run. A BFB update brings a matching HBN version with
it, and installing that HBN on a DPU still running the older BFB breaks the DPU.
Reprovisioning is deliberately paced and tenant-aware, so a DPU can sit on the old
BFB for days while the new services are already being pushed at it.

A held DPU keeps serving traffic while it waits, so the hold is not a drain and
nothing is disrupted by waiting.

This governs **when** a declared service version reaches a DPU. It does not judge
**whether** that version belongs there. The only question asked is whether a DPU
matches its own `DPUDeployment`, so a deployment that pairs a service version with
an incompatible BFB is rolled out faithfully. Keeping those coherent stays with
whoever writes the config, deliberately: a compatibility check here would also
reject the test builds that qualifying a new service version depends on.

```toml
[dpf]
enabled = true
# Default. Set false so that service-update holds wait for deliberate release.
dpu_service_sync_enabled = true
```

`dpu_service_sync_enabled` selects **who** opens the gate for background service synchronization, never whether one exists. Deliberate provisioning still releases its own required holds regardless of this setting. The following table shows who releases a service-update hold under each setting:

| Setting | Who releases the hold |
| --- | --- |
| `true` (default) | NICo releases it on its own, but only for a host that is `Ready`, carries no tenant instance, and whose DPU currency checks all pass. |
| `false` | Background service synchronization does not release holds. Use [`dpf service-sync release`](#dpf-service-sync-alias-ss--list-and-release-dpuservice-holds) for a deliberate service update, or complete required DPU reprovisioning. |

Hosts whose DPU currency checks report drift keep their service-update hold under either setting. Background service synchronization also retains holds for hosts carrying a live tenant instance. You can request release with `--instance-id`, accepting tenant disruption, provided the host still carries the named instance and all its DPUs pass the currency checks. The currency check does not compare Astra flavor templates. Follow the [Astra rollout hold procedure](#service-vpc-and-additional-sf-capacity) before publishing new positive slots to existing Astra DPUs. For Astra DPUs missing newly configured slot bridges, complete explicit reprovisioning and installed-inventory verification before manual release. No form of service-sync release bypasses the DPU currency check.

<Warning>
This behavior ships on and changes rollout timing **without any operator action**. On upgrade, existing `DPUServiceConfiguration` and `DPUDeployment` objects are re-applied as disruptive, so DPUs enter `NodeEffect` and NICo begins releasing holds for idle, up-to-date hosts. Sites that want to schedule that themselves should set `dpu_service_sync_enabled = false` **before** upgrading.
</Warning>

Examples of situations that prevent background service synchronization from opening the gate include:

- **The site has set `dpu_service_sync_enabled = false`.** Background service synchronization cannot release the held DPUs, so service updates require deliberate release or the required DPU reprovisioning.
- **A host never reaches `Ready`.** A DPUService version that breaks host
  provisioning strands hosts in `HostInit`, and the fix is a new DPUService
  version those hosts cannot receive while they are held. Releasing by hand is
  how such a host is recovered.
- **A host carries a live tenant instance.** Use `--instance-id` to request release for the named instance, accepting tenant disruption.

The `carbide_hosts_dpu_service_sync_pending_count` gauge counts hosts with outstanding records on the [`dpf service-sync list`](#dpf-service-sync-list) worklist as of the replica's last successful read. The `carbide_hosts_dpu_service_sync_oldest_pending_age_seconds` gauge reports the age in seconds of the oldest outstanding hold, measured from its initial request.

Both gauges carry two labels. The `above_sla` label is `true` when the host is past the SLA of its current state. The `in_use` label is `true` when an instance is allocated on the host. The automatic release does not apply to a host with an instance, so a non-zero count for `in_use="true"` is expected during a rollout.

On a site that has applied the NICo alert rules, the `NicoHostsAboveSLAWithDpuServiceSyncHold` alert warns when held hosts are past the SLA of their current state. The alert does not show that the hold is the cause. Refer to [DPUService rollout holds](../observability/alerts.md#dpuservice-rollout-holds) for the rule, how to respond, and how to aggregate the gauges.

#### DPU Agent Bootstrap CA

The containerized DPU agent has its own bootstrap policy. If the table is absent and no DPU agent `extra_helm_values` overlay sets `bootstrapCa`, its init container preserves the historical PXE download:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "legacy_download"
# Optional. When set, this must be the full endpoint URL, not a PXE base URL.
url = "http://carbide-pxe.forge/api/v0/tls/root_ca"
```

The URL override changes where the bundle is downloaded. It does not establish
bootstrap trust by itself. HTTPS authenticates this fetch only when the shared
DPU agent image already trusts the endpoint's certificate chain.

Use the following configuration to project an operator-managed bundle into the
init container:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "mounted"
object_kind = "secret"
name = "nico-bootstrap-ca-v1"
key = "ca.crt"
```

Use the following equivalent ConfigMap configuration:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "mounted"
object_kind = "config_map"
name = "nico-bootstrap-ca-v1"
key = "ca.crt"
```

The shared published DPU agent image does not contain a site-specific trust anchor, so DPF does not expose an `embedded` source. The `mounted` source validates and installs the projected bundle. It fails closed when the bundle is absent or invalid and never falls back to the legacy download. Upgrade the DPU agent image and NICo API before selecting `mounted`. If the table is absent, NICo generates no `bootstrapCa` Helm value, and the chart retains the legacy download unless a DPU agent `extra_helm_values` overlay sets `bootstrapCa`. NICo merges that overlay key by key over its generated values, so an overlay can select a mounted bundle or a custom download URL. Keys the overlay omits keep the values generated from the table. Remove such an overlay before relying on the table or its absence. Mounted mode requires the DPU agent chart's `certsDir` to remain at its default `/opt/forge`. The main container uses this fixed CA installation path too.

The init container also installs the packaged `nico-service-vpc-ipam` executable into the host CNI directory (`/opt/cni/bin` by default). The chart always passes this installation option, so deploy the DPU agent image from the same release as the chart.

The referenced object must exist in the `dpu-agent` workload namespace in every
target DPU cluster. DPF does not propagate ConfigMaps, so create one in each
cluster. To propagate a Secret from the host cluster, apply DPF's established
label:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: nico-bootstrap-ca-v1
  namespace: dpf-operator-system
  labels:
    dpu.nvidia.com/image-pull-secret: ""
type: Opaque
stringData:
  ca.crt: |
    -----BEGIN CERTIFICATE-----
    ...
    -----END CERTIFICATE-----
```

The label name is historical. The CA is public and is not an image-pull
credential. Confirm that the Secret has appeared in the target DPU cluster
before enabling `mounted`.

The NICo API reads changes under `[dpf]` only at startup. Updating only the
contents of an object with the same name does not guarantee a pod restart or a
newly installed CA. Use the following sequence for a mounted root rotation:

1. Create a new versioned Secret or ConfigMap containing an overlap bundle with
   both the old and new roots.
1. Set `[dpf.dpu_agent_bootstrap_ca].name` to the new object name and restart
   `carbide-api`.
1. Wait for DPF to reconcile the service template and for every affected DPU
   agent pod to roll and run its init container again.
1. Verify that each pod installed the overlap bundle at
   `/opt/forge/forge_root.pem` and can authenticate the NICo API certificate
   chain.
1. Rotate the NICo API certificate chain to one that terminates at the new root.
   While the overlap bundle is installed, verify that every affected DPU agent
   can authenticate the new server chain.
1. Create another versioned object without the old root and repeat the
   configuration, restart, reconciliation, and verification steps. Remove the
   old objects only after that rollout succeeds.

When pinning a root, verify that the NICo API serves the issuing intermediate
certificate with its leaf. This policy controls trust-anchor selection. If each
replacement intermediate chains to the pinned root and the server presents the
complete chain, clients can validate leaf certificates across those rotations
without replacing the bundle. If an intermediate chains to a different root,
stage and verify an updated root bundle before rotating the server chain. TLS
server certificate validation remains necessary even if the DPU agent no
longer presents a client certificate for mutual TLS. It does not authenticate
the preceding artifact or provisioning chain. Those inputs still require
integrity protection and a trusted boot mechanism such as Secure Boot.

### 3.6. Set the site-wide BMC root credential

DPF provisions DPUs out-of-band over Redfish and needs the BMC password
applied to the hardware. NICo uses the configured **site-wide BMC root**
credential to create the `bmc-shared-password` Secret in `dpf-operator-system`.
It retries every 60 seconds if bootstrap starts before the credential is
available. After NICo creates the Secret, it stops polling and keeps the
original value across restarts and later site-wide rotations.

During a rolling update, Core replicas older than NICo 2.5 can copy a newly
staged target password into the shared Secret while DPUs still use the
previous password. See the
[shared Secret retention change](https://github.com/dsx-ai-factory/infra-controller/pull/9649).

Configure it through a watched Kubernetes Secret, through the API, or by seeding
the persistent credential store directly.

**Through setup.sh**, export `NICO_DPF_BMC_ROOT_PASSWORD` before running setup.
After a DPF-enabled Core deployment is accepted, the script creates or reuses
`nico-system/nico-bmc-v0-credentials`, stores the credential with username
`admin`, and passes Helm overrides that mount it and select authoritative
`local` ownership. Declining deployment leaves this Secret untouched. A later
non-DPF Core deployment preserves the setup-managed mount only when the
installed release already uses it; a stray Secret is not adopted. Those
command-line overrides take
precedence over the matching Core values. On later runs, setup reuses its marked
Secret without requiring the variable; if the variable is supplied with a
different value, setup fails rather than replacing version 0. This path cannot
replace a different credential-file Secret named in the Core values.

**Through a watched Secret**, configure the `nico-api` chart to mount a sparse
credential file containing only `bmc_site_wide_root`. The exact Secret creation
and chart values are in [helm-prereqs → DPF](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#dpf).
Set `nico-api.credentials.bmcSiteWideRootSource: local` with the
`existingSecret` values before Core is deployed. Creating the Secret after
installation does not mount it; adding the mount later requires a Core values
update and rollout. The mounted Secret can supply version 0 before NICo
creates the shared Secret. NICo reloads the mounted credential file without
a restart. With DPF enabled, local v0 is required before Core starts on fresh and
existing sites whenever v0 is current or the current target cannot be resolved.
This prevents a rolling update from activating local ownership while an older
replica can still register a DPU that uses the shared credential.
If the local v0 entry is lost, restore the same value. Use a Kubernetes Secret
for this credential.

The local entry supplies only version 0 of the BMC root. In `local` mode it uses
environment-then-file precedence, never falls back to Vault or Postgres for v0,
and rejects API add/delete operations for v0 with instructions to update the
local source. After any managed device begins using version 0, keep that local
value unchanged: replacing it does not update BMC hardware or convergence
records. Use coordinated BMC credential rotation to advance to version 1 or
later. For DPF sites, see [Rotate a DPU that uses the shared Secret](#rotate-a-dpu-that-uses-the-shared-secret).
The versioned credential then comes from the persistent backend; the file
schema has no versioned BMC root key. See
[Credential Sources](../configuration/credential-sources.md#precedence).

**Through the API**, once carbide-api is running and version 0 uses `backend`
mode, or `local_first` without a local override:

```bash
nico-admin-cli -a <api-url> credential add-bmc --kind=site-wide-root --password='<password>'
```

<Warning>
`nico-admin-cli` takes the password only as an argument, so it lands in shell
history and in the process argument list. Run it from a shell with history
disabled, or use the seeding path below, which avoids both.
</Warning>

In `local_first` or `backend` mode, you can set the bootstrap credential while
NICo is running. NICo creates `bmc-shared-password` on its next retry if the
Secret is still absent.

**By seeding the persistent credential store**, to have the credential in place
before carbide-api first starts. This likewise requires `backend` mode or
`local_first` without a local override. For a Vault-backed site:

```bash
read -rs -p 'Site-wide BMC root password: ' BMC_ROOT_PASSWORD && echo
printf '{"UsernamePassword":{"username":"root","password":"%s"}}' \
  "${BMC_ROOT_PASSWORD}" \
  | vault kv put <kv-mount>/machines/bmc/site/root -
unset BMC_ROOT_PASSWORD
```

`read -rs` keeps the password off the terminal and out of shell history, and
`printf` is a shell builtin, so the value never appears in a process argument
list.

On a site deployed with `helm-prereqs`, `siteCredentials` in
`helm-prereqs/values.yaml` provides this credential and the two Unified
Extensible Firmware Interface (UEFI) site defaults as a Kubernetes Secret that
nico-api reads as its credential file, ahead of Vault. Refer to
[Site Credentials Secret](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#site-credentials-secret).

Until the credential is set, DPU provisioning cannot proceed and Site Explorer
does not run: it requires this credential plus the host and DPU UEFI site
defaults, and fails each iteration with `MissingCredentials` until all three are
present.

<Note>
The BMC site-wide root seeds SuperNIC lockdown IKM version 0 only when that lockdown credential is absent. Lockdown IKM and BMC credentials then remain independent. Before locking a card, follow the [IKM security requirements](../architecture/supernic_lockdown_key_management.md#key-derivation-function-kdf). Preserve the [credential and Core database backups required for recovery](../architecture/supernic_lockdown_key_management.md#backup-and-recovery).
</Note>

#### Rotate a DPU that uses the shared Secret

<Warning>
Before staging a new target, verify that `DPFOperatorConfig.status.version`
reports a supported release at or above 30.0.0 and that every NICo API replica
runs NICo 2.5. Core checks this field at startup, including when the operator
uses a custom image tag. Keep the site-wide target fixed while upgrading these
components.
</Warning>

For a separately managed DPF installation, follow your site's DPF upgrade
procedure and verify that `DPFOperatorConfig.spec.deploymentMode` is
`zero-trust` for Redfish provisioning. Use the
[Core-only Helm upgrade](upgrade.md#core-only-helm-upgrade) to preserve the
installed DPF release. Deploy or restart every NICo API replica after the DPF
upgrade so Core reads the installed DPF version.

Existing DPUDevices keep using `bmc-shared-password` until their next BMC
credential rotation. After the updated NICo API replicas are running, stage
the next site-wide target with
[`credential rotate --type=bmc`](nico-admin-cli/commands/credential/credential-rotate.md).

NICo starts rotation when the managed host is idle in `Ready`. A forced
request for a DPU on an assigned host waits until the host returns to `Ready`.

- With `bmc_rotation_enabled = true`, eligible DPUs converge automatically.
- With `bmc_rotation_enabled = false` (the default), request convergence with
  [`credential force-bmc set`](nico-admin-cli/commands/credential/credential-force-bmc-set.md)
  using the DPU's BMC MAC address.

On rotation, DPF moves the DPUDevice directly to a per-DPU Secret for the
target version. Confirm that `spec.bmcCredentialSecretName` and
`status.bmcCredentialSecretName` name that same Secret and that
`BMCCredentialsReady` is `True` for the current generation.

### 3.7. Mark hosts as DPF-managed in expected machines

Whether a given host is provisioned via DPF or via iPXE is decided per host,
in the *expected machines* list that NICo loads on startup. The relevant
field is **`dpf_enabled`** on each expected-machine entry. A host is
provisioned via DPF only when all of the following are true:

1. The host has a DPU.
1. Effective `[dpf].enabled` is `true` (the site-wide default; section 3.5).
1. `dpf_enabled = true` on that host's expected-machine entry.

**The per-host default is `true`.** When `dpf_enabled` is omitted, it is stored as `true` — DPF is the default provisioning path (iPXE is deprecated). To keep a host on iPXE, set `dpf_enabled = false`.

There are several operator paths that can set this field. They are described
below in the order an operator typically uses them.

#### 3.7.a. `nico-admin-cli expected-machine add` — create a new entry

Adds a new expected-machine row. `--dpf-enabled` is optional; **omitting it
stores `true`** (DPF is the default).

```bash
nico-admin-cli expected-machine add \
  --bmc-mac-address 1a:1b:1c:1d:1e:1f \
  --bmc-username admin \
  --bmc-password secret \
  --chassis-serial-number CHASSIS-SN-001 \
  --dpf-enabled true
```

#### 3.7.b. `nico-admin-cli expected-machine patch` — partial update via flags

Updates an existing entry in place. The lookup key is `--bmc-mac-address`
(or `--id <UUID>`). Omitting `--dpf-enabled` **preserves** the existing
value.

```bash
nico-admin-cli expected-machine patch \
  --bmc-mac-address 1a:1b:1c:1d:1e:1f \
  --chassis-serial-number CHASSIS-SN-001 \
  --dpf-enabled true
```

#### 3.7.c. `nico-admin-cli expected-machine update --filename` — single-host update from JSON

Updates one entry from a JSON file. Use `chassis_serial_number`, not
`serial_number`. Omitted or `null` metadata clears the stored name,
description, and labels, including in the example below. Refer to the
[expected-machine update reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/expected-machine/expected-machine-update.md)
for required fields, preservation rules, and legacy fallback behavior.

`em.json`:

```json
{
  "bmc_mac_address": "1a:1b:1c:1d:1e:1f",
  "bmc_username": "admin",
  "bmc_password": "secret",
  "chassis_serial_number": "CHASSIS-SN-001",
  "dpf_enabled": true
}
```

```bash
nico-admin-cli expected-machine update --filename em.json
```

To change only DPF, use `expected-machine patch` with `--dpf-enabled`
and a BMC MAC address or ID selector.

#### 3.7.d. `nico-admin-cli expected-machine replace-all --filename` — destructive full reload

Wipes the entire `expected_machines` table and re-creates it from the file.
The file shape is a wrapper object whose `expected_machines` array uses the
same per-entry shape as `update`:

`em-all.json`:

```json
{
  "expected_machines": [
    {
      "bmc_mac_address": "1a:1b:1c:1d:1e:1f",
      "bmc_username": "admin",
      "bmc_password": "secret",
      "chassis_serial_number": "CHASSIS-SN-001",
      "dpf_enabled": true
    }
  ]
}
```

```bash
nico-admin-cli expected-machine replace-all --filename em-all.json
```

<Warning>
This replaces the entire set. On success, NICo deletes expected machines
whose BMC MACs you omit from the file. If an omitted BMC MAC still belongs
to a machine or is linked to an explored endpoint, NICo rejects the entire
replacement unless you pass `--allow-delete-with-actual-inventory`.
An entry that omits `dpf_enabled` defaults to `true`. To keep a host on iPXE,
set `dpf_enabled` to `false` explicitly.
Refer to the [Core build requirement](../provisioning/expected-inventory.md#version-compatibility).
</Warning>

#### 3.7.e. Quick reference

| Goal | Path |
| --- | --- |
| Add a new host with DPF enabled | `nico-admin-cli expected-machine add … --dpf-enabled true` |
| Change DPF on an existing entry | `nico-admin-cli expected-machine patch … --dpf-enabled true` |
| Replace the entire inventory | `nico-admin-cli expected-machine replace-all --filename em-all.json` |
| Inspect current value | `nico-admin-cli expected-machine show <bmc-mac>` |

### 3.8 Enabling DPF for Existing (Ingested) Nodes

You can enable the DPF flag on an already discovered host without force-deleting or recreating it by using:

```bash
nico-admin-cli dpf enable <host-id>
```

After changing the DPF status for a host in this way, you should trigger a reprovisioning for all the DPUs under a host (using its host ID). For environments where a host has multiple DPUs, make sure to trigger reprovisioning for all DPUs under the host; otherwise, NICo will not transition the node to DPF-managed status.

**Note:** The `nico-admin-cli dpf enable` command updates the DPF flag only for the currently ingested machine. If you later force-delete the host, this change is lost—on rediscovery, the DPF setting will revert to whatever is present in your `expected_machines` database.

---

### Site-wide partial-multiplane maintenance

In `carbide.toml`, `partial-multiplane` controls whether Astra provisioning
initializes all planes in maintenance mode. It defaults to `enabled`. To skip
initialization of planes in maintenance mode during provisioning, set:

```toml
[ewethers_config]
partial-multiplane = "disabled"
```

Core reads this setting at startup. Setting `enabled`
initializes all planes in maintenance mode once per provisioning. `disabled` skips
that step, leaving newly provisioned planes in their default enabled state.
Legacy MAC/IP inventory skips maintenance initialization for either value.

This setting does not restrict CLI or REST maintenance requests, configuration
delivery, or DPU observations. Operators can request maintenance changes after
provisioning with either value. Saved requests remain in effect.

Changing the setting does not change existing plane states. It affects the
initialization script in newly provisioned Astra flavors, including after
reingestion or reprovisioning.

## 4. Start carbide-api to create the DPF initialization objects

Once everything in sections 1–3 is in place, deploy Core with
`[dpf].enabled = true`. A fresh installation does not need a preliminary
DPF-disabled startup.
DPF initialization in carbide-api is **startup-only**: the `[dpf]` config is read
once when the process comes up, and that is the only point at which the DPF
initialization objects are created in the host cluster.

On startup with `[dpf].enabled = true`, carbide-api creates the following
objects in the `dpf-operator-system` namespace. It does this **once for each active
deployment** in `[dpf.deployments.*]` (BF3 always, plus enabled BF4 generic or
Astra deployments), using that deployment's own `bfb_url`, `flavor_name`, and
`deployment_name`:

- A `Secret` (`bmc-shared-password`) holding the BMC password shared across
  deployments. NICo creates it after the credential is configured and keeps
  the first published value.
- A `BFB` CR named `bf-bundle-<sha256(bfb_url)>`, from the deployment's `bfb_url`
- A `DPUFlavor` CR (BF3/generic BF4) or `DPUFlavorTemplate` CR (Astra) named
  `<flavor_name>-<spec-hash>`. The 16-character hex suffix is a SHA-256 digest
  of the flavor spec or template; changing it, including adding or changing
  `[dpf.proxy]`, `[[dpf.registry_mirrors]]`, or `[dpf].extra_bfcfg_parameters`,
  produces a new name. BF3 and generic BF4 DPUs reprovision when the flavor
  changes. Existing Astra DPUs receive template changes when they are next
  reprovisioned.
- A set of `DPUServiceInterface`, `DPUServiceTemplate`,
  `DPUServiceConfiguration`, and `DPUServiceNAD` CRs, one per mandatory
  DPUService (`dts`, `doca-hbn`, `carbide-dpu-agent`, `carbide-dhcp-server`,
  `carbide-fmds`, and `carbide-otelcol`). The set is built from the deployment's
  resolved services -- either its `[dpf.deployments.<name>.services]` override if
  set, otherwise the top-level `[dpf.services]`.
- A `DPUDeployment` CR named after the deployment's `deployment_name`, which
  references the BFB, its flavor resource, and the service templates above. For
  Astra, it uses `flavorTemplate`, which the DPF operator renders into a
  per-DPU `DPUFlavor`; otherwise it uses `flavor`. The operator then reconciles
  these into actual `DPUService` and per-DPU resources.

Because this path runs only at process start, **any change to `[dpf]`** —
enabling DPF for the first time, changing a deployment's BFB URL, renaming a
`DPUDeployment`/flavor resource, adding or removing BF4 deployment tables,
pinning a different chart/image version under `[dpf.services.*]` or a
deployment's `[dpf.deployments.<name>.services]`, or adding/changing
`[dpf.proxy]`, `[[dpf.registry_mirrors]]`, or `[dpf].extra_bfcfg_parameters` —
**requires a carbide-api restart** for the new configuration to take effect.

---

## Appendix: `nico-admin-cli dpf` command reference

`nico-admin-cli` ships a top-level `dpf` subcommand group for inspecting and
toggling DPF state on already-ingested hosts and for diffing the running DPF
service stack against the configured one. The full set is listed below.

> **Important**: All `dpf enable` changes are written to the
> machine's metadata only. **They are wiped on force-delete** and on
> rediscovery the host reverts to whatever its expected-machine entry says.
> To persist the per-host DPF setting, update the expected-machines table
> (see section 3.7). This is useful when you want to reprovision a host that
<Tip>
All `dpf enable` changes are written to the machine's metadata only. **They are wiped on force-delete** and on rediscovery the host reverts to whatever its expected-machine entry says.

To persist the per-host DPF setting, update the expected-machines table (refer to [Mark hosts as DPF-managed in expected machines](#37-mark-hosts-as-dpf-managed-in-expected-machines)). This is useful when you want to reprovision a host that was not previously managed by DPF, using the DPF framework.
</Tip>

### `dpf enable` — turn DPF on for a host

```bash
nico-admin-cli dpf enable <host-machine-id>
```

| Argument | Required | Notes |
| -------- | :------: | ----- |
| `<host-machine-id>` | yes | Must be a **host** machine id; DPU IDs are rejected. |

Sets `machines.dpf.enabled = true` on the given host's runtime row by calling
the `ModifyDPFState` RPC.

### `dpf disable` — turn DPF off for a host

```bash
nico-admin-cli dpf disable <host-machine-id>
```

| Argument | Required | Notes |
| -------- | :------: | ----- |
| `<host-machine-id>` | yes | Must be a **host** machine id; DPU IDs are rejected. |

Sets `machines.dpf.enabled = false` on the host's runtime row. **Refused when
the host was ingested via DPF** (`Used For Ingestion` is true, both
client-side and server-side): disabling DPF on a DPF-ingested host would
leave its DPF CRs (`DPUNode`, `DPUDevice`, `DPU`) orphaned and inconsistent.
To move the host off DPF, force-delete it first. Add `--allow-delete-with-orphaned-dpf-crds` to `machine force-delete` when DPF is disabled for the site, DPF cleanup fails, or retained Service VPC interfaces must be discarded.

### `dpf show` — inspect DPF state for one or all hosts

```bash
# One host
nico-admin-cli dpf show <host-machine-id>

# All hosts (paginated by --internal-page-size)
nico-admin-cli dpf show
```

| Argument | Required | Notes |
|---|:---:|---|
| `<host-machine-id>` | no | If omitted, lists DPF state for **every** host. DPU IDs are rejected. |

Output for a single host prints `Enabled` and `Used For Ingestion` flags; the
multi-host form prints a table with one row per host. DPUs are excluded
from the all-hosts list.

### `dpf snapshot` — dump DPF CRs for a host

```bash
nico-admin-cli dpf snapshot <host-machine-id>
```

| Argument | Required | Notes |
|---|:---:|---|
| `<host-machine-id>` | yes | Must be a host machine ID; DPU IDs are rejected. |

Calls the `GetDpfHostSnapshot` RPC and prints the `DPUNode`, `DPUDevice`, and
`DPU` CRs that DPF currently has for the given host. Useful for diagnosing
why a host is stuck during DPF-based provisioning.

### `dpf service-version` (alias: `sv`) — diff configured vs. deployed services

```bash
nico-admin-cli dpf service-version
# or
nico-admin-cli dpf sv
```

No arguments. Prints a table comparing each configured DPF service
(`[dpf.services.*]` from the site config if given or read it from
the compile time version) against what is actually deployed
in the cluster:

| Column | Meaning |
| --- | --- |
| `Service` | Logical service name (`dts`, `doca-hbn`, ...). |
| `Config Helm Version` | Helm chart version used by NICo. |
| `Live Helm Version` | Helm chart version currently deployed; suffixed with `(match)` or `(DIFFERS)`, or `n/a` if not deployed. |
| `Config Docker Tag` | Image tag used by NICo (`-` if unset). |
| `Live Docker Tag` | Image tag currently deployed; suffixed with `(match)` or `(DIFFERS)`, or `n/a` if not deployed. |

A `DIFFERS` row indicates the running stack does not match the carbide-api
config and that a carbide-api restart (section 4) is needed to reconcile the
configured versions onto the cluster.

### `dpf service-sync` (alias: `ss`) — list and release DPUService holds

Inspects and releases the DPF maintenance holds described in
[DPUService rollout gating](#dpuservice-rollout-gating). Use it when NICo cannot open the gate itself: a site running with `dpu_service_sync_enabled = false`, a host that never reaches `Ready`, or a host carrying a live tenant instance.

#### `dpf service-sync list`

```bash
# Every machine DPF is waiting on, longest wait first (paginated by --internal-page-size)
nico-admin-cli dpf service-sync list

# One host's recorded history instead of the outstanding worklist
nico-admin-cli dpf service-sync list --machine-id <host-machine-id>
```

| Argument | Required | Notes |
| -------- | :------: | ----- |
| `--machine-id` (alias `--id`) | no | Prints that host's recorded sync history. Omit it for the fleet-wide worklist. |

The worklist form is the only way to discover which machines to name, because the
release call has no fleet-wide form. Its columns are:

| Column | Meaning |
| --- | --- |
| `Machine Id` | The host DPF is waiting on. |
| `State` | The host's managed state. NICo releases on its own only from `Ready`, so anything else here is a reason the machine is still waiting. It is not the whole story: a `Ready` host can still be held because one of its DPUs is not yet current, which this column does not show. |
| `Waiting Since` | First time DPF was seen waiting on this machine. It survives repeat requests, so it measures the whole wait rather than the last observation. |
| `Age` | How long that wait has run, rendered as `2d3h`, `4h5m`, or `6m`. |
| `Instance` | Set when the host is currently allocated, so tenant impact is visible before any machine is named. |

The history form prints `Requested At`, `Completed At` (or `outstanding`), and
`Completed By`, newest first. `Completed By` reads `nico` for an automatic
release, `operator` for one performed through this command, and `-` while the
sync is still outstanding. It needs no paging, because the database caps the
history retained per machine.

#### `dpf service-sync release`

```bash
# One or more hosts, either after a single flag or by repeating it
nico-admin-cli dpf service-sync release --machine-id <host-id> [<host-id> ...]

# The hosts running these instances, accepting that their tenants are disrupted
nico-admin-cli dpf service-sync release --instance-id <instance-id> [<instance-id> ...]
```

| Argument | Required | Notes |
| -------- | :------: | ----- |
| `--machine-id` (alias `--id`) | one of the two | One or more **host** machine IDs. DPU IDs are rejected, because the hold is per node and accepting one would silently widen the request from a single DPU to every DPU on its host. An assigned host is declined here; name its instance instead. |
| `--instance-id` | one of the two | Releases the hosts currently running these instances even though they are assigned. Naming an instance is the acknowledgement that its tenant will be disrupted, and each consent covers only the instance named, so a host reallocated since is declined again. |

The two selectors are mutually exclusive and exactly one is required. There is
deliberately no fleet-wide form, and a single call releases at most **256**
machines, so `list | xargs release` cannot reconstruct one. Batching stays
possible, but only in visible, deliberate chunks.

One row is printed per host, in request order, followed by a
`N released, N deferred, N already handled, N failed` summary:

| Result | Meaning |
| --- | --- |
| `released` | The hold was lifted and the pending sync completed. |
| `not pending` | Nothing was owed for this machine. A repeat call reports this, which is what makes the command safe to run in a loop. |
| `deferred: DPU awaits reprovisioning` | A DPU still differs from its `DPUDeployment`, so its OS is about to be replaced. The sync stays outstanding, and retrying achieves nothing until that DPU has been reprovisioned. |
| `deferred: host assigned` | The host is assigned and was named by machine ID. Name its instance instead. The sync stays outstanding. |
| `deferred: DPU could not be evaluated` | A DPU could not be checked at all, usually because Kubernetes was unreachable. Unlike an outdated DPU this is worth retrying. |
| `failed` | The attempt failed part-way. The sync stays outstanding, so retry. |

Among the per-host results, only a `failed` row makes the command exit
non-zero. A deferral is a documented answer and `not pending` is what a repeat
run reports, so neither breaks a drain-until-clean loop.

A command-level failure also exits non-zero, but prints no result table at all.
A batch over the cap, an unknown or DPU machine ID, a missing authorization, and
an unreachable API all land here, because the request is rejected before any
host is acted on. Treat an empty result table as "nothing was released", not as
"nothing was owed".

<Note>
Releasing by hand relaxes the **host-state** requirement, and `--instance-id` also permits release for a host carrying the named instance. Every DPU is still checked against its `DPUDeployment` first, but the currency check does not compare Astra flavor templates. Follow the [Astra rollout hold procedure](#service-vpc-and-additional-sf-capacity) before manually releasing hosts whose DPUs lack newly configured slot bridges. The whole request is also validated before anything is released, so a mistyped ID cannot leave half a batch released behind it.
</Note>

Both subcommands are operator-only. The underlying RPCs are granted to the admin
CLI identity alone, because releasing a hold restarts DPU services and, for an
assigned host, disrupts a tenant.

### Quick reference

| Goal | Command |
| --- | --- |
| Turn DPF on for an already-discovered host (transient) | `nico-admin-cli dpf enable <host-id>` |
| Turn DPF off for a host (refused after DPF ingestion) | `nico-admin-cli dpf disable <host-id>` |
| Show DPF state for one host | `nico-admin-cli dpf show <host-id>` |
| List DPF state for all hosts | `nico-admin-cli dpf show` |
| Snapshot DPF CRs for a host | `nico-admin-cli dpf snapshot <host-id>` |
| Diff configured vs. deployed DPF service versions | `nico-admin-cli dpf service-version` |
| List machines waiting on a DPUService rollout | `nico-admin-cli dpf service-sync list` |
| Show one host's DPUService sync history | `nico-admin-cli dpf service-sync list --machine-id <host-id>` |
| Release the DPUService hold for a host | `nico-admin-cli dpf service-sync release --machine-id <host-id>` |
| Release it for an assigned host, disrupting its tenant | `nico-admin-cli dpf service-sync release --instance-id <instance-id>` |

---

## Appendix: Building the NICo DPUService images and charts

The mandatory DPUServices that carbide-api deploys through DPF
(`carbide-dpu-agent`, `carbide-dhcp-server`, `carbide-fmds`, and
`carbide-otelcol`) are built from this repository under `bluefield/`. These are
NICo's own images and belong in the **same registry you push Core/REST to** —
build and push them there, then point `[dpf.services.*]` at them.

```bash
cd bluefield
export CARBIDE_IMAGE_REGISTRY=<your-registry>   # default nvcr.io/nvidia/carbide
export DPU_AGENT_PKG_VERSION=<tag>              # the image/chart version

# arm64 container images (forge-dpu-agent, forge-dhcp-server, carbide-fmds,
# forge-dpu-otel-agent, otelcol-contrib)
cargo make docker-build-all

# Helm chart packages for the matching DPUService charts
cargo make helm-package-all

# then docker push / helm push each to <your-registry>
```

The chart sources are in `bluefield/charts/` (`nico-dpu-agent`,
`nico-dhcp-server`, `nico-fmds`, `nico-otelcol`); each values file starts
with the `### DPF contract ###` block that DPF/carbide-api populates at
deploy time. Point carbide-api at your pushed images/charts via the
`[dpf.services.<svc>]` blocks ([refer to section 3.5](#35-enable-dpf-in-the-nico-site-config)): `helm_repo_url`, `helm_chart`,
`helm_version`, `docker_repo_url`, `docker_image_tag`, and
`docker_image_pull_secret = "nico-pull-secret"`. Unset services fall back to
the built-in defaults (public NGC for `dts`/`doca_hbn`; private `carbide-dev`,
needs `nico-pull-secret`, for the NICo DPUService images).

The DTS (`doca-telemetry`) and `doca-hbn` services, and the DPF operator and
operand images, are NVIDIA-published on NGC and **pull anonymously by default**
— no build or registry needed. To mirror them into your own registry (air-gapped
or one-registry setups), refer to
[helm-prereqs → DPF images and registries](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#dpf-images-and-registries)
(`NICO_DPF_IMAGE_REPO`/`_TAG`/`_PULL_SECRET` for the operator image;
`NICO_DPF_HELM_REPO_*` for the operand/service charts).
