# helm-prereqs

Installs the full prerequisite stack for NICo Core and NICo REST on a bare-metal Kubernetes cluster. Everything is orchestrated by a single script:

```bash
export NICO_IMAGE_REGISTRY=<nico-image-registry>      # unless using --skip-core --skip-rest
export NICO_CORE_IMAGE_TAG=<nico-core-image-tag>      # unless using --skip-core
export NICO_REST_IMAGE_TAG=<nico-rest-image-tag>      # unless using --skip-rest
# export REGISTRY_PULL_SECRET=<registry-pull-secret> # optional; authenticated registries only

# DPF DPU provisioning installs by DEFAULT — set these two, or pass --skip-dpf:
export NICO_DPF_DPU_INTERFACE=<control-plane-nic>     # NIC facing the DPUs
export NICO_DPF_DPU_CLUSTER_VIP=<free-routable-ip>    # DPU cluster control-plane VIP
# Optional: seed the watched version-0 credential Secret before Core starts.
# export NICO_DPF_BMC_ROOT_PASSWORD=<existing-site-wide-password>
# Optional: KMIP KEK provider client material (ca.pem, client.pem, client.key).
# export NICO_KMIP_CLIENT_DIR=/path/to/kmip-client

./setup.sh        # interactive - prompts before deploying Core and REST
./setup.sh -y     # non-interactive - deploys everything (DPF included)
./setup.sh -y --skip-dpf   # ... when not using DPF to provision managed hosts
./setup.sh -y --skip-vault # ... without HashiCorp Vault (Postgres credential store, cert-manager CA issuer)
```

> DPF provisioning is on by default, even without site controller DPUs.
> Set the interface and VIP when DPF is enabled; the BMC password variable
> is optional. See [DPF](#dpf) for opt-out options and credential requirements.

## Local Core prerequisites

The [local development values](values/local-development.yaml) reuse this chart
for Core's CA, Issuer, SSH host key, Vault Secrets and connection ConfigMaps.
They do not install operators, configure Vault, create databases, or register a
REST site. Cert-manager and a namespace must exist before installation; Helm's
`--create-namespace` can create the release namespace. Vault and PostgreSQL must
be configured separately at the endpoints in that values file.

From the repository root, with the development cluster's kubeconfig selected:

```bash
helm upgrade --install nico-core-prereqs helm-prereqs \
  --namespace nico-system --create-namespace --wait --timeout 5m \
  --values helm-prereqs/values/local-development.yaml \
  --set-file certManager.localCA.certificate=dev/certs/localhost/ca.crt \
  --set-file certManager.localCA.privateKey=dev/certs/localhost/ca.key \
  --set-file sshHostKey.privateKey=crates/ssh-console/tests/fixtures/ssh_host_ed25519_key \
  --set-file sshHostKey.publicKey=crates/ssh-console/tests/fixtures/ssh_host_ed25519_key.pub
```

These repository fixtures and the profile's Vault root token are public local
development credentials. Supply your own files and token outside an isolated
development cluster. Helm stores supplied values in its release Secret.

`certManager.localCA.enabled` defaults to `false`. When enabled, both
`certificate` and `privateKey` must be supplied as PEM strings; neither is
generated. The chart creates `nico-local-ca`, `nico-roots` and the namespaced
`local-ca-issuer`. It rejects `externalSecrets.enabled=true` or
`certManager.siteRoot.create=true`, which would introduce competing CA/trust
owners. With `vault.enabled=false`, it also requires
`certManager.siteIssuer.create=false`: the site issuer would otherwise reference
the disabled `site-root` Secret. Point consuming certificates at the namespaced
`local-ca-issuer`. The local profile disables the site issuer, Vault PKI/bootstrap
jobs and the Vault Issuer.
It preserves the supplied CA on repeated installs; changing the supplied files
changes the rendered Secret data and requires coordinating certificate renewal.

`sshHostKey.create` defaults to `true`. Optional `privateKey` and `publicKey`
strings default to empty. An explicit private key overrides the existing Secret;
without it the chart reuses the existing private key, or generates one if absent.
The console requires OpenSSH format, so this profile's command supplies the
existing OpenSSH fixture. `publicKey` is written as provided, including empty;
the console derives its public key from the private key. Keep the same inputs on
upgrades to preserve host identity. Key-format and CA/key-pair validation remain
the consuming services' responsibility.

`createNamespace` defaults to `true`; the managed namespace has a Helm `keep`
policy. The local profile sets it to `false` because the namespace is created
separately. The chart then neither owns nor deletes it. Do not toggle ownership
on an existing deployment without a planned migration.

`postgresql.host`, `port` and `database` populate Core's connection ConfigMap.
The latter two default to `5432` and `nico_system_nico`. Different ports or
database names require `postgresql.enabled=false`; this configures the connection
but does not provision an external database or its credentials. The local
profile uses the separately deployed CloudNativePG database.

Use a fresh development cluster when switching from Tilt-created prerequisite
objects: Helm rejects existing objects owned outside this release. No automatic
adoption is performed. Uninstalling this release removes its Secrets, Issuer and
ConfigMaps and interrupts dependent services; it does not remove the external
namespace, Vault, PostgreSQL or their data.

## Local REST trust

`certManager.localCA.rest.enabled` defaults to `false`. Set it to `true` only
with `certManager.localCA.enabled=true` and its explicit PEM `certificate` and
`privateKey` inputs. The existing local-CA exclusions still apply:
`externalSecrets.enabled=false` and `certManager.siteRoot.create=false`.
This option adds two `ca-signing-secret` TLS Secrets, one ClusterIssuer and
three Temporal server Certificates to the same prerequisite release. It creates
no namespaces, workloads, databases or site registration.

The optional namespace and issuer settings are nonempty strings:

| Setting | Default | Purpose |
| --- | --- | --- |
| `certManagerNamespace` | `cert-manager` | The controller's cluster-resource namespace, where the ClusterIssuer reads its CA Secret. Match the controller's configuration. |
| `certManager.localCA.rest.namespace` | `nico-rest` | REST signing service's copy of the CA Secret. |
| `certManager.localCA.rest.temporalNamespace` | `temporal` | Namespace for the three Temporal Certificates and their DNS SANs. |
| `certManager.localCA.rest.issuerName` | `nico-rest-ca-issuer` | ClusterIssuer name; REST client certificate issuer references must match. |

All selected namespaces and cert-manager must exist first. If the REST and
controller namespaces are equal, the chart creates only one copy of the CA
Secret. Fixed Certificate names `server-interservice-cert`, `server-cloud-cert`
and `server-site-cert` produce Secrets named `server-interservice-certs`,
`server-cloud-certs` and `server-site-certs`, respectively. They preserve the
local Temporal TLS identities and service names, use RSA-2048 keys, last 2160
hours and renew 360 hours before expiry. Service DNS SANs follow the configured
Temporal namespace with the `cluster.local` DNS suffix; the logical names
`interservice.server.temporal.local`, `cloud.server.temporal.local` and
`site.server.temporal.local` remain fixed. Temporal must mount those Secrets and
wait for Certificate readiness before starting. Helm's resource installation
completion alone does not establish certificate issuance.

The chart is the sole owner of these objects. Existing objects from the local
setup script or Kustomize are not adopted; use a fresh development cluster for
this ownership change. Upgrades preserve the supplied CA inputs; no CA is
generated. Changing the CA requires coordinating certificate renewal and trust
with all consumers. Disabling this option or uninstalling the release removes
its REST trust resources and interrupts dependent consumers. Preserve the CA
inputs before removal and reuse them when restoring retained data. Cert-manager
owns generated certificate Secrets; their deletion follows its controller's
certificate owner-reference configuration.

## Documentation

For complete step-by-step deployment instructions, see the **[Quick Start Guide](https://docs.nvidia.com/infra-controller/documentation/getting-started/quick-start-guide)** in the NICo documentation site. The Quick Start Guide covers:

1. Building NICo containers
2. Preparing the Kubernetes cluster
3. Configuring the site (environment variables, values files, MetalLB, VIPs, preflight)
4. Running `setup.sh`
5. Connecting the OOB network
6. Discovering your first host
7. Verifying the deployment

For manual phase-by-phase installation (re-running individual phases, debugging failures), see the **[Reference Installation](https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/reference-installation)** guide.

To upgrade an existing NICo installation to a new release using `setup.sh`, refer to the **[Upgrading NICo](https://docs.nvidia.com/infra-controller/documentation/operations-day-2/upgrading-nico)** guide. `setup.sh` is idempotent and handles upgrades in place — the same script and values files used for initial installation are the upgrade mechanism.

For the optional site-local monitoring stack (metrics + logs + traces: Prometheus, Grafana, Loki, Tempo, OTEL), see **[observability/README.md](observability/README.md)**.

## Directory structure

```text
helm-prereqs/
├── setup.sh                    # Main deployment script - runs all phases sequentially
├── preflight.sh                # Pre-flight validation (also run automatically by setup.sh)
├── clean.sh                    # Teardown script - removes everything in reverse order
├── unseal_vault.sh             # Vault init + unseal (called by setup.sh Phase 4, Vault installs only)
├── bootstrap_ssh_host_key.sh   # SSH host key generation (called by setup.sh Phase 4)
├── check-external-service-vips.py  # Core VIP preflight (called by preflight.sh)
├── check-mat-service-cidr.py   # machine-a-tron BMC network vs ServiceCIDR preflight
├── ingestion-rate-report.sh    # machine-a-tron ingestion curves from the database timestamps
├── helmfile.yaml               # Helmfile release definitions for all prerequisite components
├── Chart.yaml                  # nico-prereqs Helm chart metadata
├── values.yaml                 # Top-level values (siteName, PostgreSQL tuning)
├── values/
│   ├── nico-core.yaml           # NICo Core deployment values (hostname, siteConfig, VIPs)
│   ├── nico-core-simulation.yaml  # NICo Core values for a machine-a-tron simulation site
│   ├── nico-core-10k-hosts.yaml   # NICo Core values for the 556-rack (10,008-host) machine-a-tron fleet
│   ├── nico-core-20k-hosts.yaml   # NICo Core values for the 1,112-rack (20,016-host) machine-a-tron fleet
│   ├── machine-a-tron*.yaml     # machine-a-tron chart values: Override Mode and the scale profiles
│   ├── nico-rest.yaml           # NICo REST deployment values (Keycloak config)
│   ├── nico-site-agent.yaml     # Site Agent deployment values (gRPC, Temporal, and bootstrap)
│   └── metallb-config.yaml     # MetalLB IP pools, BGP peers, and advertisements
├── templates/                  # nico-prereqs Helm chart templates (PKI, ESO, PostgreSQL)
├── operators/                  # Raw manifests and operator values (local-path, MetalLB, Contour/Envoy, cert-manager, Vault, ESO)
│   └── dpf/                    # DPF manifests/templates (DPF installs by default; --skip-dpf to opt out)
├── keycloak/                   # Dev Keycloak deployment and token helper scripts
└── observability/              # Optional monitoring stack (Loki, Tempo, OTEL, Prometheus, Grafana)
```

## Pre-setup checklist

Before running `setup.sh`, walk through these in order. Each step links to the
config it edits.

1. **Pick your IP plan.** Carve out two CIDR blocks reachable from the
   provisioning network: an *external* pool for `nico-api` and an *internal*
   pool for `nico-dhcp`, `nico-dns`, `nico-pxe`, and `nico-ssh-console-rs`.
   Reserve VIPs for enabled external Services, including each `nico-dns` replica.
   Reserve NTP VIPs only when using the bundled external NTP Services, with
   addresses for each configured replica and address family.
   → `values/metallb-config.yaml` IPAddressPool blocks.
2. **Wire MetalLB to your network.** Set per-node `BGPPeer` ASNs / addresses
   (BGP mode), or switch to `L2Advertisement` for non-BGP environments.
   → `values/metallb-config.yaml` BGPPeer / BGPAdvertisement / L2Advertisement.
3. **Fill in site identity.** `siteName` (top-level) plus the TOML block under
   `nico-api.siteConfig.nicoApiSiteConfig`: sitename, initial_domain_name,
   site_fabric_prefixes, deny_prefixes, pools, networks.
   → `values.yaml` and `values/nico-core.yaml`.
4. **Pin per-service VIPs into nico-core.** For enabled external Services,
   each chart's `externalService.annotations.metallb.universe.tf/loadBalancerIPs`
   (or `perPodAnnotations` for `nico-ntp` / `nico-dns`) must use VIPs from the
   pools in step 1. Assign NTP VIPs only when using the bundled external NTP
   Services. Site NTP server addresses do not need MetalLB reservations.
   → `values/nico-core.yaml`.
5. **Set the DHCP hook parameters.** Under `nico-dhcp.config.kea.hookParameters`,
   set `nameservers` to the VIP of Unbound or another recursive resolver that
   resolves site, infrastructure, and external names. Do not use a `nico-dns`
   VIP; it serves authoritative zones only. For the Kea DHCPv4 NTP fallback,
   set `ntpServer` to comma-separated reachable IPv4 site NTP addresses or
   the bundled NTP Service's IPv4 VIPs from step 4. Kea uses this list for
   option 42 when `siteConfig.ntp_servers` has no IPv4 address. If you use only site NTP
   servers, set `nico-ntp.externalService.enabled: false` to skip the bundled
   LoadBalancer Services, or set `nico-ntp.enabled: false` to skip the chart.
   Reserve and assign NTP VIPs only when using the bundled external Services.
   In step 6, point `carbide-ntp.forge` at reachable site NTP addresses or the
   assigned bundled VIPs for each DPU-local DHCP fallback family you use:
   A records for IPv4 and AAAA records for IPv6.
   Set `provisioningServer` to the PXE Service VIP from step 4. Replace the
   chart placeholders with addresses reachable from the DPU network.
   Refer to [Configure NTP for DHCP Clients](../docs/provisioning/ip-and-network-configuration.md#configure-ntp-for-dhcp-clients)
   for the separate Kea DHCPv6 and DPU-local DHCP settings.
   → `values/nico-core.yaml`.
6. **Decide how the `.forge` compatibility zone is served.** Built-in unbound
   (enable in `values/nico-core.yaml`) or your external DNS. Required for
   existing DPUs that look up `carbide-api.forge`, `carbide-pxe.forge`,
   `carbide-ntp.forge`, etc. See *DPU compatibility DNS* below.
7. **Export the runtime env vars** (registry, image tags, optional pull
   secret) — see *Environment variables* below.
8. **DPF (DPU provisioning) — on by default.** Set the controller interface and
   a DPU-routable cluster VIP, or explicitly opt out if you won't use DPF to
   provision managed-host DPUs. Follow [DPF](#dpf) for the required inputs and
   when to configure the site-wide BMC credential.

9. **[RMS (Rack Management Service)](https://docs.nvidia.com/rms/documentation/home/) - on by default.**
   Unless you pass `--skip-rms`, export `NICO_RMS_IMAGE_TAG` (required; the
   image tag is decoupled from the chart).

   Phase 5c installs the rack-manager chart from the `helm-prereqs/nv-rms` git
   submodule (pinned to a reviewed
   [nv-rms](https://github.com/dsx-ai-factory/nv-rms) commit; initialized
   automatically) with mTLS certificates issued by the `site-issuer`
   ClusterIssuer. Phase 5 provisions the `rms` database on `nico-pg-cluster`.

   Air-gapped sites clone nv-rms out-of-band and set
   `NICO_RMS_CHART=<clone>/helm` instead. Refer to *Building the RMS image*
   below.

   NICo Core's chart defaults already point the component manager at
   `rms-api-server.rack-manager.svc.cluster.local:8801`; the namespace is fixed
   to `rack-manager` to match, so no Core config change is needed. Set
   `NICO_RMS_IMAGE_REPO` only for a mirrored or self-built image (the default
   NGC image is entitlement-gated).

10. **KMIP KEK provider (opt-in).** To wrap the credential store's keys with a
    key held in a KMIP server instead of Vault Transit, export
    `NICO_KMIP_CLIENT_DIR`, mount the Secret it creates, and declare the
    provider in the site config. Refer to
    [Opting in to the KMIP KEK provider](#opting-in-to-the-kmip-kek-provider).

11. **Install without Vault (opt-in).** To run the site without HashiCorp
    Vault, keep its credentials in Postgres through `[secrets]` in the site
    config and pass `--skip-vault`. The installer then issues the Core, RMS,
    Flow, and site-agent service certificates from the `site-issuer`
    ClusterIssuer (Flow's Temporal client certificate stays on
    `nico-rest-ca-issuer`), and preflight checks the Core values for anything
    that still needs Vault. Refer to
    [Installing without Vault](#installing-without-vault).

### Building the RMS image

The default `rms-api` image on NGC is entitlement-gated. Most sites build it
themselves and push it to the same registry as the other NICo images:

```bash
git submodule update --init helm-prereqs/nv-rms   # or your own nv-rms clone
cd helm-prereqs/nv-rms
# One version for the binary metadata, the image tag, and NICO_RMS_IMAGE_TAG,
# derived from the pinned checkout (for example, v0.10.0-rc2):
RMS_VERSION="$(git describe --tags --always)"
docker build \
  --build-arg VERGEN_GIT_SHA="$(git rev-parse HEAD)" \
  --build-arg VERGEN_GIT_DESCRIBE="${RMS_VERSION}" \
  -t "${NICO_IMAGE_REGISTRY}/rms-api:${RMS_VERSION}" .
docker push "${NICO_IMAGE_REGISTRY}/rms-api:${RMS_VERSION}"
export NICO_RMS_IMAGE_REPO="${NICO_IMAGE_REGISTRY}/rms-api"
export NICO_RMS_IMAGE_TAG="${RMS_VERSION}"
```

Build from the submodule commit (or your pinned clone) so the image matches
the chart. The `VERGEN_*` build args stamp version metadata; the build works
without a `.git` directory because of them.

After the above is done, run `./setup.sh -y` (DPF, RMS, and Vault install by
default; add `--skip-dpf`, `--skip-rms`, or `--skip-vault` to opt out).

## Configuration reference

Detailed field-by-field instructions for each values file live in the
[Quick Start Guide — Step 3](https://docs.nvidia.com/infra-controller/documentation/getting-started/quick-start-guide#step-3--configure-the-site).
The tables below summarize the keys that must be set per site.

### Environment variables

| Variable | Required | Description |
|----------|----------|-------------|
| `KUBECONFIG` | No | Path to your cluster kubeconfig. Optional when the current kubectl context already points at the target cluster. |
| `REGISTRY_PULL_SECRET` | No | **Raw** NGC API key or registry password (e.g. `nvapi-...`). This value is passed verbatim as the docker password — do **not** point it at a file path or a JSON dockerconfig. Leave unset for public, preloaded, or externally managed image pulls. |
| `REGISTRY_PULL_USERNAME` | No | Username for generated pull secrets. Defaults to `$oauthtoken` (correct for `nvcr.io` API-key auth). |
| `NICO_IMAGE_REGISTRY` | Yes, unless `--skip-core --skip-rest` | Base image registry for all NICo images (e.g. `my-registry.example.com/nico`) |
| `NICO_CORE_IMAGE_NAME` | No | NICo Core image name under `NICO_IMAGE_REGISTRY`. Defaults to `nico`, matching `make images`. Set to `nvmetal-carbide` for CI and NGC registries that use the legacy name. Must be one lowercase path component without a tag. Not used with `--skip-core`. |
| `NICO_CORE_IMAGE_TAG` | Yes, unless `--skip-core` | NICo Core image tag (e.g. `v2025.12.30-rc1`) |
| `NICO_REST_IMAGE_TAG` | Yes, unless `--skip-rest` | NICo REST image tag (e.g. `v1.0.4`) |
| `NICO_SITE_UUID` | No | Stable UUID for this site. If unset, `setup.sh` tries to reuse the UUID from a prior install (site-agent ConfigMap). If that fails, it adopts an existing REST site with the same name, or mints a UUID and seeds the site record itself. |
| `NICO_MANAGE_DEFAULT_STORAGE_CLASS` | No | Whether `setup.sh` marks `local-path` as the default StorageClass. Defaults to `true`. Set to `false` when the cluster already has an operator-managed default StorageClass. |
| `NICO_STORAGE_CLASS` | No | StorageClass used by Vault data/audit PVCs. Defaults to `local-path-persistent`. Unused with `--skip-vault`. |
| `NICO_INSTALL_CONTOUR` | No | Install the optional Contour/Envoy ingress controller after MetalLB. Defaults to `false`; set to `true` only when the cluster does not already provide an ingress controller. |
| `PREFLIGHT_CHECK_IMAGE` | No | Image used for preflight per-node checks. Defaults to `busybox:1.36`; set to a local mirror for air-gapped clusters. |
| `NICO_SKIP_DPF` | No | Set to `true` to skip DPF. This overrides `NICO_INSTALL_DPF`; explicit command-line flags take precedence. |
| `NICO_INSTALL_DPF` | No | `true` (default) installs DPF. `false` skips it. See [DPF](#dpf) for precedence. |
| `NICO_SKIP_RMS` | No | Skip the Rack Management Service (rack-manager chart, phase 5c), which installs **by default**. Same as `--skip-rms`. Defaults to `false`. |
| `NICO_SKIP_VAULT` | No | Install without HashiCorp Vault, which installs **by default**: skip the Vault install and unseal phases, render no Vault resources in `nico-prereqs` (on an existing Vault site, after nothing references Vault any more), and deploy Core, RMS, Flow, and the site-agent with certificates from the `site-issuer` ClusterIssuer and the Core Vault settings disabled. Same as `--skip-vault`; `NICO_INSTALL_VAULT=false` is honored too. Defaults to `false`. Accepts `true` or `false` only; any other value stops setup with `Error: NICO_SKIP_VAULT must be true or false (got '<value>')`, and `NICO_INSTALL_VAULT` is validated the same way, with its own name in the message. The choice is not stored: pass the flag or keep the variable set on every run. Not an uninstall: on a site that runs Vault it is a configuration change. Refer to [Installing without Vault](#installing-without-vault). |
| `NICO_RMS_IMAGE_TAG` | Unless RMS is skipped (`--skip-rms` / `NICO_SKIP_RMS=true`) | RMS API server image tag (git-describe style, e.g. `v0.10.0-rc2`). No default - the chart fails at render without one. See `setup.sh` header for the full `NICO_RMS_*` family (chart override, image repo, NGC key). The namespace is fixed to `rack-manager` - NICo Core dials the service by that name. |
| `NICO_DPF_SRC` | No | Local `NVIDIA/doca-platform` checkout to install the DPF operator chart from (air-gapped or self-managed sites). Defaults to unset - the chart comes from the pinned commit: the `helm-prereqs/doca-platform` git submodule in a git checkout, or a shallow clone of the commit in `helm-prereqs/doca-platform.pin` when running from the packaged chart. |
| `NICO_DPF_NGC_API_KEY` | No | NGC API key for `dpf-pull-secret` and the Argo CD helm repository secrets. Defaults to `REGISTRY_PULL_SECRET`. |
| `NICO_DPF_NICO_NGC_API_KEY` | No | NGC API key with access to the NICo DPUService images (`nico-pull-secret`). Defaults to `NICO_DPF_NGC_API_KEY`. |
| `NICO_DPF_K8S_API_VIP` / `NICO_DPF_K8S_API_PORT` | No | Host-cluster API server address/port that DPUs must reach. Defaults are derived from the `kubernetes` Endpoints — override when the derived address is not routable from the DPUs. |
| `NICO_DPF_COREDNS_UPSTREAM` | Required for DPF if the Kea `nameservers` value is empty | Override for the resolvers that the DPU cluster CoreDNS forwards to: IP addresses separated by spaces or commas. Defaults to `nico-dhcp.config.kea.hookParameters.nameservers` from the core values file, which `setup.sh` reads in every DPF run that does not set the override, including with `--skip-core`. Reading the file needs `python3` with PyYAML. CoreDNS spreads queries across all listed resolvers, so each one must serve the `.forge` zone. Unless `--skip-dpf`, preflight reports an error when neither source has a value. With `--ignore-preflight-errors`, `setup.sh` stops at the start of phase 5b when neither source has a value. |
| `NICO_DPF_DPU_INTERFACE` | When DPF is enabled | Controller interface on which keepalived advertises the DPU cluster VIP. This interface need not be a DPU interface. |
| `NICO_DPF_DPU_CLUSTER_VIP` | When DPF is enabled | Unused IPv4 address that managed-host DPUs use to reach their Kamaji control plane. |
| `NICO_DPF_BMC_ROOT_PASSWORD` | No (DPF only) | Existing site-wide BMC password used to seed `nico-system/nico-bmc-v0-credentials` after Core deployment is accepted and before Core starts. setup.sh stores username `admin`, mounts the Secret as the authoritative version-0 credential source, and unsets the variable before invoking child tools. A DPF-enabled rerun reuses the Secret and rejects a different value rather than changing a credential managed hardware may use. Declining Core deployment leaves the Secret untouched. A later non-DPF Core deployment preserves this configuration only when the installed release already uses it; a stray Secret is not adopted. Using the variable with `--skip-core` or `--skip-dpf` is an error. Not needed when `siteCredentials` renders the credential file, and not usable with it: setup fails when the Core values already name a different `existingSecret`. Refer to [Site Credentials Secret](#site-credentials-secret). |
| `NICO_DPF_METALLB_POOL` | No | MetalLB address pool used to advertise the DPU cluster VIP. When unset, the VIP LoadBalancer Service is skipped — the VIP must then be routable from the DPUs by other means. |
| `NICO_KMIP_CLIENT_DIR` | No | Directory holding `ca.pem`, `client.pem`, and `client.key` for the opt-in KMIP KEK provider. When set, `setup.sh` creates or updates the `nico-system/nico-kmip-client` Secret from them before Phase 6 and refuses to overwrite a Secret it did not create. An error with `--skip-core`. Refer to [Opting in to the KMIP KEK provider](#opting-in-to-the-kmip-kek-provider). |
| `NICO_DPF_IMAGE_REPO` | No | DPF operator image repository. Defaults to the public `nvcr.io/nvidia/doca/dpf-system`. Point at your own registry (mirror or self-built) to match where you push Core/REST images. See [DPF images and registries](#dpf-images-and-registries). |
| `NICO_DPF_IMAGE_TAG` | No | DPF operator image tag. Defaults to the version in `dpf-versions.toml`, prefixed with `v`. Set separately when your self-built image uses a different tag than the chart version. NICo checks the version that the operator reports, which is the `TAG` the image was built with, not this image tag. Preflight checks the installed DPF version only when the image tag is on the release line of `dpf-versions.toml`. Phase 5b checks the reported and target versions and applies the image-tag release floor when it can parse both versions. Start a custom tag with the `vMAJOR.MINOR.PATCH` of the build `TAG`, for example `v30.0.0-site1`. Refer to [DPF images and registries](#dpf-images-and-registries). |
| `NICO_DPF_IMAGE_PULL_SECRET` | No | Pull secret for the DPF operator/DOCA images. Unset by default — the GA `nvidia/doca` images are public and pull anonymously. Set only for a private DPF/DOCA registry or mirror. |
| `NICO_DPF_HELM_REPO_OCI` / `_HTTPS` / `_CARBIDE` | No | Argo CD helm repository URLs DPF pulls operand/service charts from. `_OCI`/`_HTTPS` default to the public `nvidia/doca` repos; `_CARBIDE` defaults to the **private** `0837451325059433/carbide-dev` (the NICo DPUService charts). Must match the `[dpf.services.*].helm_repo_url` carbide-api requests — override in lockstep when mirroring. |

### `values.yaml`

| Key | Default | Must change? | Description |
|-----|---------|-------------|-------------|
| `siteName` | `"TMP_SITE"` | **Yes** | Site identifier, injected into postgres pods as `TMP_SITE` |
| `imagePullSecrets.ngcNicoPull` | `""` | No (auto) | Pull secret for NICo Core images. Set automatically by `setup.sh` from `REGISTRY_PULL_SECRET` when provided. |
| `vault.enabled` | `true` | No | Render the chart's Vault resources: the `vault-nico-issuer` ClusterIssuer, the cert-manager Vault-auth ServiceAccount, the `vault-pki-config` Job, the `nico-vault-token` and `nico-vault-approle-tokens` Secrets, the `vault-cluster-info` ConfigMap, and the Vault TLS bootstrap Certificates. Running `setup.sh --skip-vault` sets it to `false` through `values/nico-prereqs-dynamic.yaml.gotmpl`. The finer `vault.*` toggles below only apply while it is `true`. Setting it to `false` never uninstalls Vault. While any consumer in the cluster still references Vault (a Deployment in `nico-system` whose environment has `VAULT_ADDR` or whose pod references the Vault Secrets or ConfigMap, or a cert-manager Certificate issued by `vault-nico-issuer`), `setup.sh --skip-vault` keeps the release's Vault resources and removes them at the end of a run that leaves no such consumer; a direct `helm upgrade` that sets it to `false` removes them immediately, while those consumers still rely on them. Refer to [Installing without Vault](#installing-without-vault). |
| `certManager.siteIssuer.create` | `true` | No | Create the `site-issuer` ClusterIssuer, a cert-manager CA issuer backed by the `site-root` Secret in the cert-manager namespace. It issues the Vault TLS bootstrap certificates, the RMS certificate with or without Vault, and, with `--skip-vault`, the Core, Flow, and site-agent service certificates. On a Vault site it renders only while `vault.tls.create` is also `true`, so a site that manages its own `site-issuer` keeps that opt-out; with `vault.enabled: false` it renders regardless of `vault.tls.create`. With `false`, `setup.sh` leaves the issuer out of its phase 2 bootstrap render, and a ClusterIssuer named `site-issuer` that signs with the `site-root` CA must exist before the RMS and Core releases. The issuer is a Helm hook with `before-hook-creation`, so each `nico-prereqs` sync deletes and recreates it; a certificate issued or renewed in that brief window waits for cert-manager's retry. |
| `vault.nicoCliClientRole.enabled` | `true` | No | Create the Vault PKI role for short-lived NICo CLI client certificates. This only defines the certificate profile; issuance access must be granted separately. |
| `vault.nicoCliClientRole.name` | `"nico-cli-client"` | No | Vault role name, and the certificate `SubjectOU` when `ou` is empty. |
| `vault.nicoCliClientRole.ou` | `""` | No | Certificate `SubjectOU` stamped on issued CLI client certs; empty means use `name`. nico-api maps the OU to the ExternalUser group, but admin-CLI authorization is gated by the issuer CN (`auth.additionalIssuerCns`), not the OU value. Do not set `"Invalid"`. |
| `vault.nicoCliClientRole.organization` | `""` | No | Optional certificate `SubjectO` value for deployments that want an additional identity marker. |
| `postgresql.instances` | `3` | No | Number of PostgreSQL replicas |
| `postgresql.volumeSize` | `"10Gi"` | No | PVC size per PostgreSQL replica |
| `postgresql.storageClass` | `"local-path-persistent"` | No | StorageClass for the nico-prereqs PostgreSQL PVCs. Override through Helm values when using a non-local StorageClass. |
| `temporal.useHaPostgres` | `auto` | No | Where Temporal's default and visibility databases live. When set to `auto`, the DBs will be created in `nico-pg-cluster`, but database location is left unchanged for an existing Site. With `postgresql.enabled: false`, `nico-pg-cluster` is an external or out-of-band PostgreSQL, and `auto` means `false` unless the DBs are already there. `true` means the DB location is `nico-pg-cluster`, and `false` means the DB lives on the deprecated standalone `postgres.postgres` StatefulSet. The flag only decides database location, not whether Temporal is deployed. Refer to [Consolidating Temporal/Keycloak onto nico-pg-cluster](#consolidating-temporalkeycloak-onto-nico-pg-cluster). |
| `keycloak.useHaPostgres` | `auto` | No | Where Keycloak's database lives. When set to `auto`, the DB will be created in `nico-pg-cluster`, but database location is left unchanged for an existing Site. With `postgresql.enabled: false`, `nico-pg-cluster` is an external or out-of-band PostgreSQL, and `auto` means `false` unless the DB is already there. `true` means the DB location is `nico-pg-cluster`, and `false` means the DB lives on the deprecated standalone `postgres.postgres` StatefulSet. The flag only decides database location, not whether Keycloak is deployed. When `values/nico-rest.yaml` disables Keycloak, `setup.sh` ignores the flag. |
| `siteCredentials.enabled` | `false` | No | Render the site-wide BMC root and the Unified Extensible Firmware Interface (UEFI) site defaults as a credential-file Secret for `nico-api`. Refer to [Site Credentials Secret](#site-credentials-secret). |
| `siteCredentials.secretName` | `"nico-site-credentials"` | No | Name of that Secret in `nico-system`. It must match `nico-api.credentials.file.existingSecret.name` in the Core values and, on a machine-a-tron site, `machineATron.siteCredentialsSecret.name` in the machine-a-tron values. |
| `siteCredentials.bmcRoot.username` / `.password` | `"root"` / `""` | No | Site-wide BMC root password that site-explorer rotates every BMC to. Leave the password empty to generate a random 32-character value on the first install, which upgrades keep. An explicit value must differ from the factory defaults, which is not checked. The username is stored but not used by NICo. |
| `siteCredentials.uefi.dpu.username` / `.password` | `""` / `""` | No | DPU UEFI site default. An empty password is generated in the same way. The username is not used. |
| `siteCredentials.uefi.host.username` / `.password` | `""` / `""` | No | Host UEFI site default, same rules. |

#### Site Credentials Secret

site-explorer refuses to explore anything until three credentials exist: the
site-wide BMC root (`bmc_site_wide_root`) and the DPU and host UEFI site
defaults (`dpu_uefi_site_default`, `host_uefi_site_default`). With
`siteCredentials.enabled: true` the chart renders them as one Secret,
`siteCredentials.secretName` in `nico-system`, whose `credentials.yaml` key is
the `nico-api` [credential file](../docs/configuration/credential-sources.md#file-source).
This is the same credential-file Secret the manual recipe above creates, with
the two UEFI defaults added. The chart writes nothing to Vault. With the default
`bmcSiteWideRootSource: local_first`, `nico-api` reads the file ahead of the
persistent backends, after the environment source if one is configured, so an
entry left in Vault by an earlier seeding is shadowed rather than removed. Set
`local` to make the file authoritative for version 0 as described above. Only
the passwords are used: site-explorer logs in with each BMC's own account and
`credential add-bmc --kind=site-wide-root` stores an empty username, so the
`username` fields are informational.

Point the Core values at the Secret before phase 6:

```yaml
nico-api:
  credentials:
    file:
      existingSecret:
        name: nico-site-credentials
        key: credentials.yaml
```

The chart is installed in phase 5, so the Secret exists when Core mounts it.
setup.sh does not verify a Secret with this name. A forgotten
`siteCredentials.enabled: true` surfaces as a phase 6 `--wait` timeout with
`nico-api` in `ContainerCreating`. The file supplies version 0 only. After
`nico-admin-cli credential rotate` publishes version N, nico-api reads it from
the persistent backend, and changing the Secret rotates no device, so keep the
values unchanged after ingestion starts. Leave `NICO_DPF_BMC_ROOT_PASSWORD`
unset: it makes setup point `existingSecret` at its own
`nico-bmc-v0-credentials` Secret, and setup fails when the Core values already
name this one. Pass the passwords through a values file or `--set-string`, not
`--set`. `--set` coerces a value that looks numeric and has no leading zero, so
`123` becomes a number and the render fails, while `0123` stays a string. The
render fails when a password is not a string.

A password left empty is generated. The chart reads the release's Secret with a
Helm `lookup` and keeps the value of the same entry, so `helm upgrade` does not
rotate it. Without such an entry it draws 32 random alphanumeric characters. An
existing credential file that does not parse, or an entry without a string
password, fails the render instead of being replaced. Fix or remove that Secret
first. An explicit value always wins. `helm template` and a client-side `--dry-run` have
no cluster, so they print fresh values on every render, while `helm install` and
`helm upgrade` keep them. Use `helm upgrade --dry-run=server` to preview the
kept values. Read the generated passwords back with:

```bash
kubectl -n nico-system get secret nico-site-credentials -o jsonpath='{.data.credentials\.yaml}' | base64 -d
```

Uninstalling the release or setting `siteCredentials.enabled: false` deletes the
Secret, so the next install generates new passwords. Save the output of that
command first when devices are already rotated to the old value.

With `siteCredentials` an explicit password sits in clear text in the operator's
values file and in the Helm release history (`helm get values`). A generated
password sits only in the rendered manifest (`helm get manifest`) and in the
Secret. That fits machine-a-tron and development sites, which the defaults
target. For a production site, create the Secret out of band (External
Secrets Operator, Sealed Secrets, or a Vault sync) and point
`nico-api.credentials.file.existingSecret` at it, as the manual recipe above
does without this block.

On a machine-a-tron site, the machine-a-tron chart reads
`bmc_site_wide_root.password` from this Secret when it renders, so a generated
password reaches the mocks without a manual step. With the scale profiles the
mock BMCs start at the site root without a copy of the password in the
machine-a-tron values. `helm-prereqs/values/machine-a-tron.yaml` disables the
lookup (`machineATron.siteCredentialsSecret.name: ""`) so Override Mode
exercises credential rotation from the factory defaults.
`machineATron.hostBmcPassword` and `machineATron.dpuBmcPassword` override the
looked-up value. Refer to
[Helm-Only Deployment](../helm/charts/nico-machine-a-tron/README.md#helm-only-deployment).

### `values/nico-core.yaml`

VIP requirements below apply to enabled external `LoadBalancer` Services.

| Key | Default | Must change? | Description |
|-----|---------|-------------|-------------|
| `nico-api.hostname` | `"api-examplesite.example.com"` | **Yes** | External DNS name for the NICo Core API |
| `nico-api.externalService.annotations...loadBalancerIPs` | `"10.180.126.177"` | **Yes** | MetalLB VIP for nico-api (from external pool) |
| `siteConfig.sitename` | `"examplesite"` | **Yes** | Short site identifier (must match `siteName` in `values.yaml`) |
| `siteConfig.initial_domain_name` | `"examplesite.example.com"` | **Yes** | Base DNS domain for the site |
| `siteConfig.dhcp_servers` | `["10.180.126.160"]` | **Yes** | DHCP service VIP(s) from your MetalLB internal pool |
| `siteConfig.site_fabric_prefixes` | `["10.180.62.72/29"]` | **Yes** | CIDRs for site fabric (instance-to-instance traffic) |
| `siteConfig.site_fabric_null_routes` | omitted | No | FNN isolation CIDRs. Omission combines configured roots, all retained tenant SitePrefixes, and retiring operator roots with retained children. Explicit lists preserve distinct CIDRs. Under mutual isolation, they must cover every retained tenant root, so `[]` is valid only without tenant roots. Open isolation does not install these routes or require coverage. Refer to [SitePrefix isolation rules](../crates/api-core/src/cfg/README.md#siteprefix-isolation-rules) |
| `siteConfig.deny_prefixes` | `["10.180.62.64/29", ...]` | **Yes** | CIDRs instances must not reach (OOB, mgmt, underlay) |
| `siteConfig.[pools.lo-ip]` ranges | `{ start = "10.180.62.84", end = "10.180.62.86" }` | **Yes** | Loopback IP range for bare-metal hosts |
| `siteConfig.[pools.vlan-id]` ranges | `{ start = "100", end = "501" }` | **Yes** | VLAN ID allocation range |
| `siteConfig.[pools.vni]` ranges | `{ start = "1024500", end = "1024800" }` | **Yes** | VXLAN Network Identifier range |
| `siteConfig.[networks.admin]` | example values | **Yes** | Admin network: `type = "admin"`, `prefix`, `mtu`, and `reserve_first`. Every IPv4 prefix requires a `gateway`. IPv6-only admin requires a configured FNN site and compatible Core and DPU-agent builds. Retain IPv4 DPU loopbacks and IPv4 VXLAN tunnel endpoints; this does not restrict the address families of physical underlay segments. Non-FNN admin requires an IPv4 prefix and gateway. Refer to [Initial Network Configuration](../docs/provisioning/ip-and-network-configuration.md#initial-network-configuration) for settings and compatibility requirements. |
| `siteConfig.[networks.<underlay>]` | `[networks.RNO1-M04-D04-IPMITOR-01]` | **Yes** | One block per underlay data-plane L3 segment to create at startup, with `type = "underlay"` and the same field requirements. Rename the block to match your site segment name. Add additional blocks for each underlay segment. |
| `nico-api / nico-dhcp / nico-pxe / nico-ssh-console-rs .externalService.annotations.metallb.universe.tf/loadBalancerIPs` | example IPs | **Yes** | Single MetalLB VIP per service. Must be inside the matching IPAddressPool from `metallb-config.yaml` (external pool for `nico-api`, internal pool for the rest). |
| `nico-dns.externalService.perPodAnnotations` | 2-element example list | **Yes** | Each list entry supplies annotations for one replica's UDP and TCP Services. Use VIPs from matching MetalLB pools. Refer to [`nico-dns` External Services](../docs/configuration/dns.md#nico-dns-external-services) for IPv6-only and dual-stack values, defaults, and primary-family restrictions. |
| `nico-ntp.externalService.perPodAnnotations` | 3-element example list | When using bundled external NTP Services | Assign MetalLB VIPs to each configured replica (three by default). List entry `[0]` applies to the LoadBalancer Service for pod `nico-ntp-0`. For IPv6-only or dual-stack Services, refer to `ipFamilyPolicy` and `ipFamilies` in the [NTP chart values](../helm/charts/nico-ntp/values.yaml). On an IPv4-default cluster, the default Service has an IPv4 VIP; dual-stack Services can have one VIP in each family. |
| `nico-dhcp.config.kea.hookParameters.nameservers` | `"REPLACE_WITH_NICO_DNS_VIP"` (chart default) | **Yes** | Comma-separated IPv4 addresses advertised to DHCP clients as DNS resolvers in option 6. The placeholder name and chart comment refer to `nico-dns`, but this setting requires a recursive resolver. Set it to the VIP of Unbound or another recursive resolver that can resolve site, infrastructure, and external names. Do not use a `nico-dns` VIP, which serves authoritative zones only. |
| `nico-dhcp.config.kea.hookParameters.ntpServer` | `"REPLACE_WITH_NICO_NTP_VIPS"` (chart default) | When Kea serves DHCPv4 and `siteConfig.ntp_servers` has no IPv4 address | Comma-separated reachable IPv4 NTP addresses for option 42. Use site NTP servers or one assigned IPv4 VIP per bundled external replica. Clients must be able to reach the addresses on UDP port 123. When `siteConfig.ntp_servers` supplies IPv4 NTP addresses, you can set `ntpServer: ""`. |
| `nico-dhcp.config.kea.hookParameters.provisioningServer` | `"REPLACE_WITH_NICO_PXE_VIP"` (chart default) | **Yes** | IP advertised as the PXE / provisioning server. Must be the `nico-pxe` VIP. |
| `nico-api.extraVolumes` / `nico-api.extraVolumeMounts` | omitted | No | Extra Pod volumes and `nico-api` container mounts, such as the Secret holding the KMIP client TLS material. Refer to [Opting in to the KMIP KEK provider](#opting-in-to-the-kmip-kek-provider). |

### `values/nico-rest.yaml`

| Key | Default | Must change? | Description |
|-----|---------|-------------|-------------|
| `nico-rest-api.config.keycloak.enabled` | `true` | No | Use bundled dev Keycloak. Set `false` for BYO IdP. |
| `nico-rest-api.config.keycloak.baseURL` | `"http://keycloak.nico-rest:8082"` | For prod | Internal Keycloak URL. Change if using external Keycloak. |
| `nico-rest-api.config.keycloak.externalBaseURL` | `"http://keycloak.nico-rest:8082"` | For prod | External Keycloak URL returned in tokens |

### `values/nico-site-agent.yaml`

The Site Agent requires no direct PostgreSQL connection or database credentials.

| Key | Default | Must change? | Description |
|-----|---------|-------------|-------------|
| `envConfig.DEV_MODE` | `"true"` | For prod | Set to `"false"` in production |
| `envConfig.CORE_GRPC_SEC_OPT` | `"2"` | No | Security mode: 0=insecure, 1=TLS, 2=mTLS (required) |
| `envConfig.CLUSTER_ID` | — | No (auto) | Site UUID. Set automatically by `setup.sh` via `--set` from `NICO_SITE_UUID`. |
| `envConfig.TEMPORAL_SUBSCRIBE_NAMESPACE` | — | No (auto) | Temporal namespace. Set automatically by `setup.sh` via `--set` from `NICO_SITE_UUID`. Must match `CLUSTER_ID`. |

### `values/metallb-config.yaml`

| Key | Default | Must change? | Description |
|-----|---------|-------------|-------------|
| `IPAddressPool (internal).spec.addresses` | `10.180.126.160/28` | **Yes** | Internal VIP CIDR for DHCP, DNS, PXE, SSH, NTP |
| `IPAddressPool (external).spec.addresses` | `10.180.126.176/28` | **Yes** | External VIP CIDR for nico-api |
| `BGPPeer[*].spec.myASN` | `4244766850` | **Yes** | Cluster-side ASN (same for all nodes) |
| `BGPPeer[*].spec.peerASN` | per-node | **Yes** | TOR router ASN (unique per node) |
| `BGPPeer[*].spec.peerAddress` | per-node | **Yes** | TOR switch IP reachable from each node |
| `BGPPeer[*].spec.nodeSelectors` | example hostnames | **Yes** | Actual node hostnames (`kubectl get nodes`) |
| Advertisement mode | BGP | For dev | For non-BGP environments: comment out BGPPeer/BGPAdvertisement, uncomment L2Advertisement |

## Setup options

`setup.sh` runs preflight validation automatically before the installation phases.
Reading the default DPF image tag requires Python 3.11 or later (`tomllib`), or the `tomli` package. This is skipped with `--skip-dpf` or an explicit `NICO_DPF_IMAGE_TAG`. Preflight reports an error without one.
Core VIP validation requires Python 3 with PyYAML installed in the `python3` environment. It parses `--core-values` as YAML, so indentation and Boolean capitalization do not affect VIP validation for enabled external `LoadBalancer` Services. Existing `externalService` configurations may omit VIP annotations for automatic allocation; explicitly blank annotations are errors. An enabled DHCPv6 external Service requires an explicit IPv6 VIP annotation. Configurable `externalService.type` values such as `NodePort` and `ClusterIP` do not require VIPs; the DHCPv6 external Service always uses `LoadBalancer`. Missing parser dependencies or invalid YAML produce a preflight error. This VIP check is skipped with `--skip-core`. A VIP used by more than one Service is a warning unless every Service on it has the same `allow-shared-ip` value, the same `externalTrafficPolicy`, and distinct protocol and port pairs, and `Local` Services share only within one chart; these warnings do not stop `setup.sh`.
The default DPU cluster CoreDNS upstream is also read from the core values file with PyYAML. This applies to every DPF run that does not set `NICO_DPF_COREDNS_UPSTREAM`, including runs with `--skip-core`.

It supports these common deployment modes:

| Option | Description |
|--------|-------------|
| `-y` | Accept routine setup prompts and preflight warnings automatically. Preflight errors still stop setup. |
| `--ignore-preflight-errors` | Continue despite ordinary errors reported in the preflight summary. Database safety errors remain fatal. Combine with `-y` to also accept routine prompts. |
| `--skip-core` | Install prerequisites and REST, but skip the NICo Core Helm release. |
| `--skip-rest` | Install prerequisites and Core, but skip all REST phases and REST repo checks. |
| `--skip-core --skip-rest` | Infrastructure-only run; image tags, image registry, and REST repo are not required. |
| `--core-values <file>` | Use site-specific Core values instead of `helm-prereqs/values/nico-core.yaml`. |
| `--flow-values <file>` | Pass a site-specific NICo Flow values file to the `flow` Helm release. Every run resets the release to the chart defaults plus the image and pull-secret settings, so Flow overrides made with `helm upgrade` outside `setup.sh` are lost unless they are in this file. The file must not set `namespaceOverride`: `setup.sh` and the site-agent address Flow in the `flow` namespace. |
| `--metallb-config <path>` | Use a site-specific MetalLB manifest file or kustomize directory. |
| `--skip-dpf` | Skip the DPF operator stack. Use for deployments that do not use DPF to provision managed-host DPUs. See [DPF](#dpf) for Core configuration. |
| `--install-dpf` | Install DPF (the default). Overrides a DPF opt-out set in the environment. If both DPF flags are passed, the last one wins. |
| `--skip-vault` | Install without HashiCorp Vault, which installs **by default**. An explicit opt-out for a site whose credentials live in Postgres: it skips the Vault install and unseal phases, renders no Vault resources in `nico-prereqs` (on an existing Vault site, after nothing references Vault any more), and deploys Core, RMS, Flow, and the site-agent with certificates from the `site-issuer` ClusterIssuer and the Core Vault settings disabled. Preflight validates the Core values against the Vault-free contract. It does not uninstall a Vault that is already running. Same as `NICO_SKIP_VAULT=true`. Refer to [Installing without Vault](#installing-without-vault). |
| `--install-vault` | Install Vault, the default. It overrides `NICO_SKIP_VAULT=true` and `NICO_INSTALL_VAULT=false` from the environment, and the last of `--skip-vault` and `--install-vault` on the command line wins. Use it to roll a `--skip-vault` site back to Vault while those variables are still set. |
| `--install-contour` | Install the optional Contour/Envoy ingress controller. The Envoy Service is `LoadBalancer` and is pinned to the `vip-pool-external` MetalLB pool, so that pool must have addresses before the install. Setup aborts if `projectcontour` already runs a Contour that NICo does not manage, rather than upgrading it with these values. |
| `--site-overlay <dir>` | Apply a site kustomize overlay after Core deploys. |
| `--with-observability` | Also install the local monitoring stack (metrics + logs + traces) after Core. Runs in every mode, including `--skip-rest`. Can also be run standalone at any time: `observability/install-observability.sh`. See [observability/README.md](observability/README.md). |
| `--debug` | Enable bash tracing. This can print secrets, so avoid it in shared logs. |

After you accept Core deployment (including with `-y`), setup renders the Core
chart with its final values and overrides, then creates missing namespaces for
enabled API and PXE legacy aliases (`forge-system` by default) before the Phase 6
Helm install. Namespaces rendered by the chart itself are left to Helm. Existing
namespaces are unchanged, and newly created alias namespaces receive no Helm
ownership metadata. Rendering, YAML parsing, namespace lookup, or creation errors
stop Core installation. `--skip-core` and declining Core deployment skip this
namespace preparation.

API aliases keep `createNamespace: false` by default. Changing it to `true` later
does not automatically adopt a namespace that setup created and can fail Helm
ownership checks. For a manual Helm command or GitOps deployment, prepare alias
namespaces through your site's namespace management, or explicitly opt in to API
namespace creation for a new namespace with no other owner. PXE has no namespace
creation option. Refer to [Legacy alias namespaces](../helm/README.md#legacy-alias-namespaces).

Preflight errors return exit code `1` in both interactive and `-y` runs unless
`--ignore-preflight-errors` is set. The override prints the errors and an explicit
continuation message. It also works with standalone `bash ./preflight.sh`.
Warnings alone still prompt for confirmation unless `-y` is set.

`REGISTRY_PULL_SECRET` is optional. When it is unset, setup does not create or
inject image pull secrets; images must be public, preloaded, or configured with
existing imagePullSecrets in values.

When `REGISTRY_PULL_SECRET` is set, preflight also validates that the exact
rendered NICo Core image ref (and any registry-qualified image refs in the Core
values file) can be pulled with it, and fails fast on bad credentials or a
missing tag instead of surfacing an `ImagePullBackOff` late in setup. The
secret is sent only to the `NICO_IMAGE_REGISTRY` host and to the Bearer token
endpoint that host advertises via `WWW-Authenticate` (a registry's token
service may live on a separate host, e.g. an SSO endpoint); refs on other
registries are probed anonymously and report warnings at most. Without the
secret, authentication, not-found, server, and transport failures are
warnings (malformed image references and unexpected HTTP responses remain
errors, as does a missing `curl` when validation is required), and an
unreachable registry host skips the image checks entirely
(air-gapped/preloaded installs).

## Opting in to the KMIP KEK provider

`nico-api` can wrap the data-encryption keys of its PostgreSQL credential store
with a key held in a KMIP server instead of Vault Transit. The server-side
steps (creating the non-exportable key and the client identity), the startup
checks, and the operating guidance are on the
[KMIP KEK Provider](https://docs.nvidia.com/infra-controller/documentation/configuration-day-1/kmip-kek-provider)
page. This section covers what the installer needs: one environment variable,
two chart values, and a TOML block in the site config.

1. **Export the client material directory.** Put the CA bundle, the client
   certificate chain, and the client key that the KMIP server issued for
   `nico-api` in one directory under exactly these names, and export it:

   ```bash
   export NICO_KMIP_CLIENT_DIR=/path/to/kmip-client   # holds ca.pem, client.pem, client.key
   ```

   When you confirm the Core deployment (or immediately, with `-y`), and before Phase 6
   installs it, `setup.sh` creates the Secret `nico-kmip-client` in
   `nico-system` from the three files and labels it
   `app.kubernetes.io/managed-by: helm-prereqs`. A declined deployment leaves
   the Secret untouched. A rerun with renewed files
   updates the Secret, and `nico-api` reads the files again on its next
   connection, so a renewed certificate needs no restart. A Secret of that name
   without the label is yours, and `setup.sh` stops rather than overwrite it.
   Leave the variable unset to manage the Secret yourself, for example through
   the External Secrets Operator; any Secret name then works. The variable is
   an error with `--skip-core`.

2. **Mount the Secret into `nico-api`.** Add the chart's `extraVolumes` and
   `extraVolumeMounts` to the Core values (`values/nico-core.yaml` or your
   `--core-values` file):

   ```yaml
   nico-api:
     extraVolumes:
       - name: kmip-client
         secret:
           secretName: nico-kmip-client
           defaultMode: 0400
     extraVolumeMounts:
       - name: kmip-client
         mountPath: /etc/nico/kmip
         readOnly: true
   ```

   `defaultMode: 0400` keeps the client key readable by root only, the user
   `nico-api` runs as in the release image and the chart. Remove it before
   running `nico-api` as a non-root user: a root-owned `0400` file is
   unreadable to any other user.

3. **Declare the provider in the site config.** Add the `[secrets]` tables to
   `nico-api.siteConfig.nicoApiSiteConfig`, with the TLS paths under the mount
   above. Every field is described in
   [Configure the Provider](https://docs.nvidia.com/infra-controller/documentation/configuration-day-1/kmip-kek-provider#configure-the-provider)
   on the feature page.

   ```toml
   [secrets]
   backends = ["postgres"]
   writer = "postgres"

   [secrets.kms]
   active = "hsm"

   [secrets.kms.providers.hsm]
   type = "kmip"
   endpoint = "kms.example.com:5696"
   ca_bundle = "/etc/nico/kmip/ca.pem"
   client_cert = "/etc/nico/kmip/client.pem"
   client_key = "/etc/nico/kmip/client.key"
   keys = { "site-kek-1" = "f0a1c2d3-5e6f-4a7b-8c9d-0e1f2a3b4c5d" }

   [secrets.routing]
   "/" = "site-kek-1"
   ```

Preflight checks the three pieces together: the directory holds the three
files; each `ca_bundle`, `client_cert`, and `client_key` path lies under an
`extraVolumeMounts` mount whose `extraVolumes` entry is a Secret; and that
Secret exists in `nico-system` with every key the paths and the volume's
`items` need, unless it is the `nico-kmip-client` Secret that `setup.sh` is
about to create, which may only exist if `setup.sh` created it. A path under
one of the chart's own mounts, such as the site CA at
`/var/run/secrets/nico-roots/ca.crt`, needs no extra volume and is accepted as
is. A missing piece
is a preflight error naming the provider table and field; a mount that is not
backed by a Secret, or a `NICO_KMIP_CLIENT_DIR` that no provider or mount uses,
is a warning. The check parses the site TOML with Python's `tomllib` whenever
the site config mentions KMIP, so such a site needs Python 3.11 or later, or
the `tomli` package, in the `python3` environment that already provides PyYAML;
without either, preflight warns that it could not look for a `kmip` provider,
or fails when `NICO_KMIP_CLIENT_DIR` is set, since that opt-in must be checked.

Each `setup.sh` run is one `nico-api` rollout. A site that already stores
credentials under Vault Transit keeps both providers configured and moves in
the two rollouts described in
[Migrating from Transit](https://docs.nvidia.com/infra-controller/documentation/configuration-day-1/kmip-kek-provider#migrating-from-transit):
one run that adds the `kmip` provider and its mount while `active` and
`[secrets.routing]` stay on Transit, and a second run that makes the KMIP
provider `active` and routes every prefix to its `kek_id`, followed by
`nico-admin-cli secrets re-wrap`. A new site, as in the example above, needs
one run.

## Installing without Vault

HashiCorp Vault installs by default and stays a supported option. Running
`./setup.sh --skip-vault`, or setting `NICO_SKIP_VAULT=true`, installs a site
without it (`NICO_INSTALL_VAULT=false` is honored too). The flag means "do not install
or configure Vault"; it never uninstalls one. Use it for a new site whose
credentials live in Postgres from the first boot, or for an existing site
after the steps in [Moving an existing Vault site](#moving-an-existing-vault-site).
The choice is not stored: every later `setup.sh` run on the site passes
`--skip-vault` again or keeps `NICO_SKIP_VAULT=true` set, and a direct
`helmfile sync -l name=nico-prereqs` exports `INSTALL_VAULT=false`, because
the dynamic values default to Vault. The KEK provider of the Postgres store
sets the production posture: the `integrated` provider requires separate
production qualification, and no KMIP server product is qualified yet
([#8658](https://github.com/dsx-ai-factory/infra-controller/issues/8658));
refer to [Secrets Storage](../docs/configuration/secrets-storage.md) before
choosing one for a production site.
Vault normally provides five things, and each has a Vault-free replacement:

| Vault provides | Without Vault |
| --- | --- |
| The credential store behind `nico-api` | The Postgres credential store, configured through `[secrets]` in the site config with an `integrated` or `kmip` KEK provider. Refer to [Day 0 Credential Store](../docs/getting-started/installation-options/day0-credential-store.md) and [Secrets Storage](../docs/configuration/secrets-storage.md). |
| PKI behind the `vault-nico-issuer` ClusterIssuer, which signs the Core, Flow, and site-agent service certificates | The `site-issuer` ClusterIssuer, a cert-manager CA issuer backed by the `site-root` Secret. The installer points Core, Flow, and the site-agent at it. It issues the RMS certificate with or without Vault. |
| The machine and UFM certificates that `nico-api` requests through Vault PKI | cert-manager `CertificateRequest` resources against `site-issuer`, selected by `use_cert_manager = true` and `use_cert_manager_ufm = true` in `[certificates]`. The installer sets both through the chart. |
| KV seeds (`vault.kvSeeds`) for the site-wide and factory-default credentials | None. The `siteCredentials` block renders the site-wide BMC root and UEFI defaults, and the admin CLI adds the factory defaults after Core is up. Refer to [Credentials without Vault](#credentials-without-vault). |
| The `nico-cli-client` PKI role for admin CLI client certificates | A client certificate from your own PKI, or a cert-manager `Certificate` issued by `site-issuer`. Refer to [Admin CLI credential without Vault](#admin-cli-credential-without-vault). |

Both issuers chain to the same CA: `site-issuer` signs with the `site-root`
key directly, and the `vault-pki-config` Job imports that same certificate and
key into Vault PKI (`templates/vault-config-job.yaml`), so `vault-nico-issuer`
signs with it too. Switching a site between the two changes the signing path,
not the trust anchor, and existing leaves stay valid until renewal.

### What setup.sh does differently

With `--skip-vault`:

- Phase 2, labeled `[2/6] cert-manager + site CA bootstrap`, installs
  cert-manager and the CRDs, renders `templates/site-root-certificate.yaml`
  and `templates/site-issuer.yaml` with `--set vault.enabled=false`, so that
  `site-issuer` renders even when `vault.tls.create` is `false`, and waits for
  the `site-root` Certificate. It creates no `vault` namespace and no Vault TLS
  Certificates.
- Phase 3 prints
  `=== [3/6] vault === Skipped (Vault disabled via --skip-vault / NICO_SKIP_VAULT / NICO_INSTALL_VAULT=false)`
  and installs no `vault` release. An existing `vault` release is left alone.
- Phase 4 creates and labels the `nico-system` namespace for Helm adoption,
  which `unseal_vault.sh` otherwise does, and runs `bootstrap_ssh_host_key.sh`.
- Phase 5 installs `nico-prereqs` with `vault.enabled=false` through
  `values/nico-prereqs-dynamic.yaml.gotmpl`, which then also skips reading the
  `vaultroottoken` Secret, and does not wait for the AppRole Secret. The chart
  renders no `vault-nico-issuer`, cert-manager Vault-auth ServiceAccount,
  `vault-pki-config` Job, `nico-vault-token`, `nico-vault-approle-tokens`, or
  `vault-cluster-info`. Everything else renders as usual: `site-issuer`,
  `site-root`, `nico-roots`, the PostgreSQL cluster, the ESO stores,
  `ssh-host-key`, and `siteCredentials`. The release notes that Helm prints
  then list the Core `--set` values for a manual deployment. One exception:
  while any consumer in the cluster still references Vault, phase 5 renders
  the release with all of its Vault resources still enabled, including the
  cert-manager Vault-auth ServiceAccount and token through which
  `vault-nico-issuer` renews certificates, so those consumers keep working.
  That retained render passes `--set vault.configJob.enabled=false`: the
  `vault-pki-config` Job is a post-upgrade hook that waits for an unsealed
  Vault, up to the release timeout, to configure a PKI that nothing new will
  use, so it does not run again and the sync does not need Vault to be
  unsealed. The completed Job from the Vault install stays, because Helm does
  not track hooks in the release. That Job's patch step is also what writes
  the real AppRole credentials into `nico-vault-approle-tokens` after every
  sync re-applies the chart's empty placeholders, so setup reads the live
  `VAULT_ROLE_ID` and `VAULT_SECRET_ID` first and hands them to the render
  through `values/nico-prereqs-dynamic.yaml.gotmpl` (the chart's
  `vault.approleSecret.roleId` and `secretId`), printing
  `Carrying the live AppRole credentials in nico-vault-approle-tokens across the sync`,
  and the sync applies those values in place of the placeholders. Each key is
  carried on its own: a missing Secret, or one with neither key, prints
  `WARNING: nico-vault-approle-tokens holds no AppRole credentials, so the sync renders the chart's empty placeholders; health-check.sh reports its keys as missing until a run with Vault installed re-creates them`
  instead, and a Secret with one key keeps it and prints a warning that names
  the missing one; a value that does not decode as base64, or any other read
  failure, stops setup before the sync with
  `Error: could not read nico-vault-approle-tokens to carry the AppRole credentials across the nico-prereqs sync; fix cluster access and rerun`
  or the matching decode error. The existing `nico-vault-token` is carried
  the same way (`Carrying the existing nico-vault-token across the sync`), so
  the retained sync does not read `vaultroottoken` and does not need the
  `vault` namespace; without that Secret it prints
  `nico-vault-token is absent, so the sync reads vaultroottoken in the vault namespace`
  and reads it. A
  consumer is a Deployment in `nico-system` that references Vault
  (a renamed Core such as `nico-api.nameOverride: carbide-api` counts too), or
  a cert-manager `Certificate` in any namespace whose `issuerRef.name` is
  `vault-nico-issuer`, whether it belongs to Core, RMS, Flow, the site-agent,
  or anything else; an absent Certificate CRD counts as no Certificates. A
  Deployment references Vault when a container or init container has an
  environment variable named `VAULT_ADDR`, or when its pod references the
  `nico-vault-token` or `nico-vault-approle-tokens` Secret or the
  `vault-cluster-info` ConfigMap through `env[].valueFrom`, `envFrom`, or a
  `secret`, `configMap`, or `projected` volume. Setup
  prints `These still reference Vault:`, the consumers as
  `deployment/nico-system/<name> (VAULT_ADDR)`, or, for a Deployment without
  `VAULT_ADDR`, with the Secrets and ConfigMap it references, as in
  `deployment/nico-system/<name> (secret/nico-vault-token)`, and
  `certificate/<namespace>/<name> (vault-nico-issuer)` lines, and
  `Keeping the Vault resources in nico-prereqs (the Vault ConfigMap and token Secrets, and the cert-manager Vault-auth ServiceAccount and token that vault-nico-issuer renews through) until no consumer references Vault.`
  A `kubectl` failure during that probe, or a missing `jq`, stops setup before phase 5 with
  `Error: could not inspect the Vault consumers (Deployments in nico-system and cert-manager Certificates) to decide whether the Vault resources can go; fix cluster access and rerun`
  instead of being read as "no consumers". Whether the resources are removed
  is decided at the end of the run; refer to the last bullet below and to
  [Moving an existing Vault site](#moving-an-existing-vault-site).
- Phase 5c passes `--set certificates.issuerRef.name=site-issuer`,
  `--set certificates.issuerRef.kind=ClusterIssuer`, and
  `--set certificates.issuerRef.group=cert-manager.io` to the RMS chart.
- Phase 6 appends these to the Core command. They are also part of the manual
  command that setup prints when you decline the `Deploy NICo Core now? [Y/n]`
  prompt with DPF off; `--skip-core` prints only a skip line:

  ```text
  --set global.certificate.issuerRef.name=site-issuer
  --set global.certificate.issuerRef.kind=ClusterIssuer
  --set global.certificate.issuerRef.group=cert-manager.io
  --set global.certificate.useCertManager=true
  --set global.certificate.useCertManagerUfm=true
  --set nico-api.vault.enabled=false
  ```

  The issuer `kind` and `group` are pinned with the name because a values file
  that selected a namespaced `Issuer` would otherwise reference a non-existent
  `Issuer/site-issuer`. Setting `nico-api.vault.enabled=false` removes the
  `VAULT_*` environment from the `nico-api` Deployment. The two cert-manager
  flags render `[certificates]` with both flags `true` and point
  `[certificates.cert_manager]` at `nico-api.machineCertificates.issuerRef`,
  which defaults to `site-issuer`. A custom `nico-api.configFiles.nicoApiConfig`
  replaces that generated config, so the flags must then be set in the TOML
  itself; refer to [Core values contract](#core-values-contract).
- Phase 7h passes the same three `global.certificate.issuerRef` values
  (`name`, `kind`, and `group`) to Flow, and phase 7i passes them to the
  site-agent. Flow's Temporal client certificate stays on
  `nico-rest-ca-issuer`, as on every site.
- `setup.sh` does not install `machine-a-tron`, so `--skip-vault` does not
  change it. Its chart defaults `global.certificate.issuerRef` to
  `vault-nico-issuer`, and `mat-k8s-controller` and `nico-site-health-probe`
  read the same value. On a site without Vault, install it with
  `--set global.certificate.issuerRef.name=site-issuer`,
  `--set global.certificate.issuerRef.kind=ClusterIssuer`, and
  `--set global.certificate.issuerRef.group=cert-manager.io`, or its
  Certificates wait on an issuer that does not exist.
- At the end of the run, after phase 7i, after phase 6 with `--skip-rest`, or
  when the REST deployment prompt is declined, setup probes the cluster again. When no consumer references Vault, it prints
  `No consumer references Vault any more: removing the Vault resources from nico-prereqs...`,
  re-syncs `nico-prereqs` without them, and confirms with
  `Vault resources removed from nico-prereqs`. Like every `nico-prereqs` sync,
  this one deletes and recreates the `site-issuer` hook, so a certificate
  issued or renewed in that brief window waits for cert-manager's retry.
  If that sync fails, the run is still complete: it prints
  `WARNING: the nico-prereqs sync that removes the Vault resources failed, so they stay in the release;`
  and the next `--skip-vault` run removes them.
  Otherwise it prints
  `These still reference Vault, so the Vault resources stay in nico-prereqs:`,
  the remaining consumers, and
  `A later setup.sh --skip-vault run that redeploys them (or reissues those Certificates from site-issuer) removes the Vault resources.`
  A failed re-probe keeps them and prints
  `WARNING: could not re-inspect the Vault consumers; the Vault resources stay in nico-prereqs. Rerun setup.sh --skip-vault once cluster access is back to remove them.`
- The DPF phase and the watched version-0 credential Secret bootstrap
  (`NICO_DPF_BMC_ROOT_PASSWORD`) are unchanged; they never used Vault.

Helm `--set` wins over the values files, so a `vault-nico-issuer` left at the
top level of the Core values, at `certificates.issuerRef` in `values/rms.yaml`,
or in `values/nico-site-agent.yaml` is overridden. Issuer references nested
elsewhere in the Core values or in `values/rms.yaml` are not. Preflight checks
for them in the Core values only.

### Core values contract

When `--skip-vault` is set and Core is not skipped, preflight validates the
Core values file (`values/nico-core.yaml` or `--core-values`) before any
cluster change. It reports an error that names the field when:

- the site TOML has no `[secrets]` section, or `siteConfig` renders no site
  TOML at all, because `nico-api` then uses the Vault credential store;
- `[secrets] backends` contains `vault` or is omitted (the default is
  `["vault"]`), `writer` is `vault` or omitted (the default is `vault`), or
  `import_from = "vault"` is set, even after a completed import;
- any `[secrets.kms.providers.*]` has `type = "transit"`, active or not,
  because every Transit provider opens its own Vault client at startup;
- the site TOML sets `use_cert_manager = false` or
  `use_cert_manager_ufm = false` under `[certificates]`, because the site TOML
  overrides the flags the chart renders. The `backend` key is irrelevant here:
  both of its values are Vault backends, and it is ignored while both flags
  are `true`;
- a custom `nico-api.configFiles.nicoApiConfig` is set and the effective
  `[certificates]` flags are not both `true`. The custom file replaces the
  chart-generated base config, and with it the flags that the `--set` values
  would have rendered. Preflight therefore builds the effective config the way
  `nico-api` does: the base config first, then the site TOML, which wins key
  by key, with tables merged recursively and lists replaced. The base is the
  custom file when it is set, and otherwise the generated config, which
  carries both flags as `true`, `[certificates.cert_manager]` from
  `nico-api.machineCertificates.issuerRef`, and no `[secrets]`. Every
  `[secrets]` rule above and the flag rule run on that effective config. A
  flag that neither file sets is an error naming
  `nico-api.configFiles.nicoApiConfig`, because `nico-api` defaults it to
  `false`; a flag set to `false` is reported against the file whose value
  wins;
- `[certificates.cert_manager] issuer_name = "vault-nico-issuer"` is set in
  the site TOML or in a custom base config, or `issuer_kind` is set to
  anything other than `ClusterIssuer` while the effective `issuer_name` is
  `site-issuer` (an omitted `issuer_name` is `site-issuer`, the `nico-api`
  default), which the bootstrap creates only as a ClusterIssuer. These
  signer rules judge only keys that a TOML file sets;
- a custom base config does not set `[certificates.cert_manager] namespace`,
  or sets it to anything other than `nico-system`: the generated config sets
  it to the release namespace, and `nico-api` defaults an absent value to
  `forge-system`, where the chart grants it no CertificateRequest
  permissions;
- an `issuerRef.name` is `vault-nico-issuer` anywhere other than the two
  places the `--set` list overrides, the top-level
  `global.certificate.issuerRef` and a subchart's own copy of it (for example
  `nico-api.global.certificate.issuerRef`, which the parent chart's global
  value takes precedence over). Examples are
  `nico-api.nvSwitchTls.issuerRef.name` and
  `nico-api.machineCertificates.issuerRef.name`. The exceptions are
  references under a disabled component (`enabled: false`, or
  `nico-api.nvSwitchTls` with both of its leaves disabled), which the chart
  does not read, such as `nico-bmc-proxy.switchTls.issuerRef.name` while
  `nico-bmc-proxy.switchTls.enabled` is `false`;
- a nested `issuerRef` whose `name` is `site-issuer`, for example
  `nico-api.machineCertificates.issuerRef` or `nico-api.nvSwitchTls.issuerRef`,
  sets `kind` to anything other than `ClusterIssuer`, because the bootstrap
  creates `site-issuer` only as a ClusterIssuer. An absent `kind` keeps the
  chart default;
- `nico-bmc-proxy.switchTls.enabled` is `true` and
  `nico-bmc-proxy.switchTls.issuerRef.name` is absent or `vault-nico-issuer`.
  That Certificate reads its own `issuerRef`, whose chart default is
  `vault-nico-issuer`, and does not follow the global issuer the installer
  overrides, so the value must be set explicitly, to `site-issuer` or to
  another issuer that chains to the site-root CA;
- `nico-api.vaultClusterInfo` is not empty, which the chart rejects when
  `nico-api.vault.enabled` is `false`;
- `nico-api.extraEnv` sets a variable named `CARBIDE_API_SECRETS*`,
  `CARBIDE_API_CERTIFICATES*`, `CARBIDE_CREDENTIAL_STORE`, or `VAULT_*`: the
  first two override both config files at runtime, the third selects the
  credential store ahead of `[secrets]`, and a Deployment whose environment
  has `VAULT_ADDR` counts as a Vault consumer;
- `nico-api.automountServiceAccountToken` is `false`: the cert-manager
  certificate provider builds its Kubernetes client from the pod's service
  account token.

It warns about values that the `--set` list above overrides, so the override
is visible: `global.certificate.useCertManager: false`,
`global.certificate.useCertManagerUfm: false`, `nico-api.vault.enabled: true`,
a top-level `global.certificate.issuerRef.name` that is neither
`vault-nico-issuer` nor `site-issuer`, and a subchart's
`global.certificate.issuerRef.name` that is not `site-issuer`. A
`[certificates.cert_manager] issuer_name` other than `site-issuer` is a
warning too, because preflight cannot tell whether that issuer signs through
Vault. It also warns
when a `vault` StatefulSet is running in the cluster, because the run leaves it
in place and keeps the Vault resources in `nico-prereqs` until no Deployment in
`nico-system` or cert-manager Certificate references Vault; refer to
[Moving an existing Vault site](#moving-an-existing-vault-site).
The check parses the site TOML, so it needs a TOML parser in the `python3`
environment that already provides PyYAML: Python 3.11 or later (`tomllib`), or
the `tomli` package; without either, it reports an error. Unlike most values
checks, these errors block the run even with `--ignore-preflight-errors`, like
the database checks. To
run them before setup, execute `./preflight.sh --skip-vault` directly; a
sourced `source ./preflight.sh` takes no flags and runs them only with
`INSTALL_VAULT=false` exported.

A minimal site config:

```toml
[secrets]
backends = ["postgres"]
writer = "postgres"

[secrets.kms]
active = "site"

[secrets.kms.providers.site]
type = "integrated"
keys = { "site-kek-1" = { env = "NICO_SECRETS_KEK" } }

[secrets.routing]
"/" = "site-kek-1"
```

The KEK Secret and the `extraEnv` entry that exposes it are described in
[Day 0 Credential Store](../docs/getting-started/installation-options/day0-credential-store.md);
a `kmip` provider works the same way, as
[Opting in to the KMIP KEK provider](#opting-in-to-the-kmip-kek-provider)
describes. Leave `[certificates]` out of the site TOML, or keep both flags
`true`.

### Credentials without Vault

Without Vault there are no `vault.kvSeeds`, so nothing seeds the site-wide
credentials or the factory defaults, and site-explorer needs the site-wide BMC
root and both UEFI defaults before it explores anything:

- Set `siteCredentials.enabled: true` in `values.yaml` and point the Core
  values at the rendered Secret with
  `nico-api.credentials.file.existingSecret.name: nico-site-credentials` and
  `key: credentials.yaml`, as [Site Credentials Secret](#site-credentials-secret)
  describes. On a site that already holds these credentials, set each password
  to the value in use; refer to the note after this list. Or add them after Core is up with
  `nico-admin-cli credential add-bmc --kind=site-wide-root` and
  `credential add-uefi --kind=host` and `--kind=dpu`, as in the
  [Quick Start Guide](../docs/getting-started/quick-start.md#set-site-wide-credentials).
- Add the factory defaults for your hardware after Core is up with
  `nico-admin-cli credential add-dpu-factory-default` and
  `credential add-host-factory-default`. They are written to the Postgres
  credential store.

Do not leave the `siteCredentials` passwords empty on a site that already holds
these credentials, for example one moved off Vault whose values are in Vault KV
or Postgres. The chart generates a random password only for an entry that has
no explicit value and no entry in the existing Secret. `nico-api` reads the
file ahead of the persistent backends, so a generated password shadows the real
one while the devices keep the old one. This holds
for both UEFI defaults whatever the policy, and for the site-wide BMC root
under the default `nico-api.credentials.bmcSiteWideRootSource: local_first`.
Set each password to the value in use, or leave `siteCredentials` disabled and
keep the credentials where they are.

On a Vault-free site, `NICO_DPF_BMC_ROOT_PASSWORD` seeds the watched version-0
Secret using the same rules as on a Vault-backed site. See
[DPF BMC credential rotation](../docs/manuals/dpf.md#rotate-a-dpu-that-uses-the-shared-secret)
for per-DPU Secrets and shared credential retention.

### Admin CLI credential without Vault

The Vault `nico-cli-client` PKI role does not exist on a Vault-free site, so
the admin CLI client certificate comes from elsewhere. Either use an
operator-managed admin PKI, as
[NICo mTLS and authorization](../docs/manuals/nico-api-auth.md#generating-client-certificates)
describes, or create a cert-manager `Certificate` with an `issuerRef` of
`ClusterIssuer` `site-issuer`, the `client auth` usage, and the operator's
identity as the Subject CN, following the requirements on that page. Its
issuer CN is `site-root`, which `values/nico-core.yaml` already lists in
`nico-api.auth.additionalIssuerCns`, so the API authorizes it as an admin CLI
identity without a ConfigMap change. Pass the issued `tls.crt` and `tls.key`
to the CLI, and the `ca.crt` from the same Secret, which is the site CA, as
`--root-ca-path`.

### Health check and teardown

The health check detects the NICo namespace from the
`nico-system-nico-database-config` ConfigMap, so it works without
`vault-cluster-info`. It then answers two separate questions:

- **Is Vault installed?** Yes when the `vault` StatefulSet exists in the Vault
  namespace. The Vault section then checks the StatefulSet and each pod's
  `vault status`. When neither the StatefulSet nor the namespace exists, the
  section reports `not installed (--skip-vault was used)` and the summary
  prints `vault address: not installed (no statefulset/vault in <namespace>)`.
  A `vault` namespace without the StatefulSet fails with
  `statefulset/vault: not found, but namespace <namespace> exists (partial/failed Vault install)`.
- **Is NICo integrated with Vault?** Yes when any Deployment in the NICo
  namespace references `VAULT_ADDR` in its environment, which the nico-api
  chart renders only while `nico-api.vault.enabled` is `true`, under whatever
  name the Core Deployment has, or references the Vault Secrets or ConfigMap
  as described for the installer, or when any cert-manager `Certificate` in any
  namespace is issued by `vault-nico-issuer`, the same consumer rule the
  installer applies. The check looks at Deployments first, then Certificates,
  and consults the `vault-cluster-info` ConfigMap, which `nico-prereqs`
  renders only while `vault.enabled` is `true`, only when no Deployment exists
  or the Deployment list failed, as before Core is installed. When the
  Deployments cannot be inspected, because `kubectl` failed or `jq` is not
  installed, it warns
  `could not inspect the Deployments in <namespace> (kubectl failed or jq is not installed); Vault integration is decided from Certificates and vault-cluster-info alone`;
  when the Certificates cannot be listed, it warns
  `could not list cert-manager Certificates; Vault integration is decided without them`,
  while a missing Certificate CRD counts as no Certificates. When NICo is
  not integrated, the integration checks are reported as skipped with
  `not configured (--skip-vault was used)`: the `vault-pki-config` Job, the
  `vault-nico-issuer` ClusterIssuer, the `nico-vault-token` and
  `nico-vault-approle-tokens` Secrets, and the `vault-cluster-info` keys. A
  Vault site whose ConfigMap is missing stays integrated, so those ConfigMap
  checks fail and name it.

The two answers combine into two more outcomes. A site that still runs Vault
after switching to `--skip-vault` is installed but not integrated, so the
Vault section warns with
`vault: running, but NICo is not configured to use it (--skip-vault); uninstall the vault release and delete the namespace when the rollback window closes`
and does not fail on that account; its pod checks still fail for a sealed or
unready Vault. When a Deployment or Certificate query failed, the integration
is unknown: the warning becomes
`vault: running; whether NICo still uses it could not be determined (a Deployment or Certificate query failed above), so keep it until a complete check says otherwise`,
and the integration checks are skipped as
`Vault integration could not be determined (a Deployment or Certificate query failed above)`
instead of `not configured (--skip-vault was used)`. A StatefulSet query that
fails for a reason other than `not found` fails with
`statefulset/vault: could not be queried (<error>)`. A partially migrated site, for example Core without Vault
while Flow or site-agent Certificates are still issued by `vault-nico-issuer`,
stays integrated and gets no such warning. A site that is integrated but has
lost its StatefulSet fails with
`statefulset/vault: not found, but NICo is configured to use Vault (<evidence>)`,
where the evidence is `deployment/<name> references VAULT_ADDR`, or
`deployment/<name> references secret/nico-vault-token` with the Secrets and
ConfigMap it references, for the first
Deployment found, `certificate/<namespace>/<name> is issued by vault-nico-issuer`
for the first such Certificate, or, when no Deployment exists or the
Deployment list failed, `vault-cluster-info exists in <namespace>`.
The `selfsigned-bootstrap` and `site-issuer` issuers are always checked. No
change is needed in `clean.sh`: every Vault step tolerates an absent Vault.

### Moving an existing Vault site

On a site that runs Vault, `--skip-vault` is a configuration change, not a
skip. Complete these first, each as described on its page:

1. Move the credentials to Postgres with the walk in
   [Migrating an Existing Vault Site](../docs/configuration/secrets-storage.md#migrating-an-existing-vault-site),
   through its last step: `backends = ["postgres"]`, `writer = "postgres"`,
   and `import_from` removed.
2. If a Transit KEK provider wraps any entry, add an `integrated` or `kmip`
   provider, route every prefix to it, run `nico-admin-cli secrets re-wrap`
   until no entry remains wrapped by the Transit key, and remove the Transit
   provider, as [Rotating and Retiring Keys](../docs/configuration/secrets-storage.md#rotating-and-retiring-keys)
   describes.
3. Confirm that Vault PKI still signs with the `site-root` CA that
   `site-issuer` signs with, as [Installing without Vault](#installing-without-vault)
   describes: the issuer that the Vault PKI role signs with (role
   `nico-cluster` on mount `nicoca` by default, `vault.pkiRole` and
   `vault.pkiMount` in `values.yaml`) must hold the `site-root` certificate,
   the `site-root` Secret must hold the matching private key, and
   `site-issuer` must be Ready. The first command reads the role's
   `issuer_ref` with the root token from the `vaultroottoken` Secret, passed
   on standard input, because the role and issuer endpoints need a Vault
   token; `nicoca/cert/ca` would show the mount's default issuer, which is not
   necessarily the one the role names.

   ```bash
   (
     set -euo pipefail
     kubectl get secret vaultroottoken -n vault -o jsonpath='{.data.token}' | base64 -d |
       kubectl exec -i -n vault vault-0 -c vault -- sh -c '
         set -eu
         export VAULT_TOKEN="$(cat)" VAULT_SKIP_VERIFY=1
         issuer="$(vault read -field=issuer_ref nicoca/roles/nico-cluster)"
         vault read -field=certificate "nicoca/issuer/${issuer}"' |
       openssl x509 -noout -fingerprint -sha256
     kubectl get secret site-root -n cert-manager -o jsonpath='{.data.tls\.crt}' | base64 -d | openssl x509 -noout -fingerprint -sha256
     kubectl get secret site-root -n cert-manager -o jsonpath='{.data.tls\.crt}' | base64 -d | openssl x509 -noout -pubkey | sha256sum
     kubectl get secret site-root -n cert-manager -o jsonpath='{.data.tls\.key}' | base64 -d | openssl pkey -pubout | sha256sum
     kubectl get clusterissuer site-issuer -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}'
   )
   ```

   The subshell stops at the first failed command, including a failure inside
   a pipeline. Do not drop `pipefail`: a failed read would otherwise feed an
   empty input to `sha256sum`, and two such failures print the same hash, which
   looks like a match.

   The two fingerprints must be identical, the two public-key hashes must be
   identical, and the issuer must report `True`. Comparing the CA, rather
   than verifying an issued leaf, also catches a Vault PKI CA that was
   replaced after the install, which a leaf issued earlier would not show.
   When the fingerprints differ, certificates from `site-issuer` would be
   rejected by every client that trusts the replacement CA: keep Vault PKI,
   and treat the CA change as a separate migration before using
   `--skip-vault`. The key check matters only for a `site-root` Secret that
   was replaced by hand, because cert-manager issues the chart's `site-root`
   as a pair: a Ready `site-issuer` proves that the Secret holds a CA
   certificate and a parseable key, not that they match, and a mismatch fails
   every certificate request after the switch with
   `x509: provided PrivateKey doesn't match parent's PublicKey`.
4. Remove any `[certificates]` override that sets a cert-manager flag to
   `false`, and replace `vault-nico-issuer` in every nested `issuerRef` of the
   Core values. The flags select cert-manager for the machine and UFM
   certificates; existing certificates stay valid until renewal.
5. Finish the [legacy PSM/NSM cleanup](#upgrading-deployments-that-bundled-psm-and-nsm)
   while Vault is installed, if the site ever ran the bundled managers.
   Preflight reports an error under `--skip-vault` while that cleanup's
   markers exist.

Then rerun the site's `setup.sh` invocation with `--skip-vault`. Preflight
warns:
`--skip-vault: a vault StatefulSet is running in namespace <VAULT_NS>; setup leaves it running and keeps the Vault resources in the nico-prereqs release until no Deployment in nico-system or cert-manager Certificate references Vault, then removes them — credentials, KEK wrapping, and certificate issuance must already have been moved off Vault (see helm-prereqs/README.md, section "Installing without Vault")`.
Three things differ from a fresh install:

- Phase 5 keeps the release's Vault resources while any consumer still
  references Vault: a Deployment in `nico-system` whose environment has
  `VAULT_ADDR` or whose pod references the Vault Secrets or ConfigMap, or a
  cert-manager `Certificate` in any namespace issued by
  `vault-nico-issuer`, which covers Core, Flow, the site-agent, and an RMS
  Certificate that still names that issuer. Those consumers keep working
  during the run, and their certificates keep renewing while Vault stays
  unsealed.
  The retained sync leaves the `vault-pki-config` Job out and carries the
  live AppRole credentials and the existing `nico-vault-token` across, so it
  completes whether or not Vault is unsealed and does not need the `vault`
  namespace; a sync with Vault installed reads `vaultroottoken` instead.
  At the end of the run, setup probes the cluster again: when the phases it
  ran have redeployed every consumer, so that none references Vault, it
  re-syncs `nico-prereqs` without the Vault resources; otherwise it lists the
  consumers that remain and says that a later `--skip-vault` run that
  redeploys them, or reissues their Certificates from `site-issuer`, removes
  the resources. A partial run therefore keeps them: `--skip-core`,
  `--skip-rest` (Flow and the site-agent), `--skip-rms`, or a declined Core
  deployment, and preflight warns up front:
  `--skip-vault: these still reference Vault and this run does not redeploy them: <consumers>; the Vault resources stay in nico-prereqs until they are migrated (redeployed without Vault, or their Certificates reissued from site-issuer)`.
  When preflight cannot run the probe, it warns
  `--skip-vault: could not inspect the Vault consumers (Deployments in nico-system and cert-manager Certificates); setup.sh stops before phase 5 while that query fails, because it keeps the Vault resources in nico-prereqs for any consumer that still references Vault`,
  and a failed re-probe at the end of the run keeps the resources.
- The Certificates of Core, Flow, and the site-agent switch issuer in place,
  as does an RMS Certificate that still names `vault-nico-issuer`:
  cert-manager reissues each one from `site-issuer` after its `issuerRef`
  changes, and the readiness waits in `setup.sh` can pass on the previous
  issuance. A pod keeps serving its Vault-issued leaf until it reloads
  the Secret or restarts; RMS reads its TLS material at startup, so after the
  run wait until the reissued Secret has arrived, which is when
  `kubectl -n rack-manager get secret rms-api-server-certificate -o jsonpath='{.metadata.annotations.cert-manager\.io/issuer-name}'`
  prints `site-issuer`, then restart it with
  `kubectl -n rack-manager rollout restart deployment/rms-api-server` so that
  it serves the `site-issuer` leaf. Both leaves chain to `site-root`, so
  clients accept either in the meantime.
- The `vault` release and its namespace stay in place, because the flag never
  uninstalls. The hook-created `vault-nico-issuer` ClusterIssuer and
  `vault-pki-config` Job, with its `vault-pki-config-sa` ServiceAccount and
  `vault-pki-config-reader` ClusterRole and ClusterRoleBinding, are not
  tracked by the `nico-prereqs` release either, so they remain until deleted.
  All of them are harmless while Vault stays healthy: `health-check.sh` keeps
  checking the Vault pods while they run, so a sealed or unready pod still
  fails its own checks, and warns that the release and namespace should be
  removed when the rollback window closes; the warning itself is not a
  failure. Remove them together at that point, after three checks. First, the
  Vault resources must have left `nico-prereqs`: either the end of a
  `--skip-vault` run printed `Vault resources removed from nico-prereqs`, or
  `helm get manifest nico-prereqs -n nico-system` lists none of
  `nico-vault-token`, `nico-vault-approle-tokens`, `vault-cluster-info`,
  `vault-nicoca-issuer-token`, and `cert-manager-vault-nicoca-issuer` (a rerun
  that finds no consumer at phase 5 renders them out without that message).
  `health-check.sh` reporting its Vault integration checks as
  `not configured (--skip-vault was used)` reflects its consumer probe, not
  the release. Second, no stored credential may still be wrapped by a Transit
  KEK: run `nico-admin-cli secrets re-wrap` again and confirm that it prints
  `No live rows remain on KEKs outside the routing config.` rather than
  `<n> rows are still wrapped by KEKs outside the routing config`, as
  [Rotating and Retiring Keys](../docs/configuration/secrets-storage.md#rotating-and-retiring-keys)
  describes, because the Transit key goes with the Vault data. Keep the key
  recoverable until the backup-retention window ends as well:
  that message covers live rows only, and restoring a Postgres backup taken
  before the re-wrap still needs the Transit key. Third,
  nothing outside the installer's releases may still use this Vault. The
  consumer probe sees only Deployments in `nico-system` and cert-manager
  Certificates; a StatefulSet, DaemonSet, Job, or CronJob that consumes the
  Vault Secrets or ConfigMap is invisible to it; a REST `powershelf-manager` or
  `nvswitch-manager` deployed
  outside the installer with its persistent credential store on this Vault
  (`VAULT_ADDR` and `VAULT_TOKEN`), or any other client, loses access to its
  credentials when the namespace goes, so move those off this Vault first.

  ```bash
  helm uninstall vault -n vault
  kubectl delete namespace vault
  kubectl delete clusterissuer vault-nico-issuer
  kubectl delete job vault-pki-config -n nico-system
  kubectl delete serviceaccount vault-pki-config-sa -n nico-system
  kubectl delete clusterrole,clusterrolebinding vault-pki-config-reader
  ```

  Deleting the namespace also deletes the `vault-cluster-keys`,
  `vaultunsealkeys`, and `vaultroottoken` Secrets and the Vault PVCs; the
  `local-path-persistent` PersistentVolumes stay `Released` until you delete
  them. `clean.sh` is a full teardown, not a Vault removal: it removes the
  `vault` release, namespace, key Secrets, and volumes whether or not this
  installer created them, so never run it on a cluster whose Vault belongs to
  something else.

Rollback is a rerun of the same invocation with `--install-vault` in place of
`--skip-vault` (the flag also overrides `NICO_SKIP_VAULT=true` and
`NICO_INSTALL_VAULT=false` left in the environment): phases 2
through 5 reinstall or re-render the Vault resources, and phase 6 restores the
`vault-nico-issuer` references and the `nico-api` Vault environment. After the
`vault` release has been removed, that rerun installs a fresh Vault with new
unseal keys and imports `site-root` into its PKI again. The credential store
stays on Postgres, which a Vault site supports. Moving writes
back to Vault follows the asymmetric rule in
[Migrating an Existing Vault Site](../docs/configuration/secrets-storage.md#migrating-an-existing-vault-site):
there is no export from Postgres to Vault.

The installer does not deploy the REST `powershelf-manager` and
`nvswitch-manager`. When started with `serve --datastore Persistent`, both
services keep device credentials in Vault. Both are deprecated in favor of RMS,
so a credential backend without Vault is not planned for them
([#5954](https://github.com/dsx-ai-factory/infra-controller/issues/5954)).
On an installation without Vault, keep the default `rms` backend for power
shelves and switches.

## Upgrading deployments that bundled PSM and NSM

The Flow chart no longer deploys PSM or NSM, and `setup.sh` does not support an
automatic upgrade from a Flow Deployment that still contains either manager
container. This check runs before preflight or any cluster mutation, including
when `--skip-rest` is set.

To preserve the bundled managers, leave the existing Flow release unchanged
and stop the upgrade. `setup.sh` cannot upgrade the other components while that
predecessor topology remains.

To replace the bundled managers with Flow only, first handle any site-specific
dependencies outside `setup.sh`. In particular, inspect custom Core values and
configuration for `componentManager.nvSwitchBackend: nsm`,
`componentManager.powerShelfBackend: psm`, `nv_switch_backend = "nsm"`, or
`power_shelf_backend = "psm"`. Move those roles to
[RMS](../docs/configuration/rms.md) or to an externally
managed endpoint, and deploy and verify that Core change using the site's
existing process. This release does not provide a Core or manager data
migration. An external endpoint must not resolve to the `psm` or `nsm` Service
removed by the Flow upgrade.

After those dependencies are handled, upgrade only the existing Flow release
from the repository root. `--reset-then-reuse-values` (Helm 3.14 or newer)
applies the new chart's defaults and keeps the site-specific values of the
existing release, such as image and registry settings; the explicit repository
and tag select the target Flow image. Do not use `--reuse-values` here: it also
reuses the previous chart's defaults, so values added by the new chart are
missing and the render fails. On Helm 4, also add `--force-conflicts`: Helm 4
applies server-side, and the `flow` Namespace and the Certificates that
`setup.sh` pre-applies are owned by other field managers, so the chart label
change is otherwise rejected with `conflict occurred while applying object
/flow /v1, Kind=Namespace`. This is a normal Helm rolling upgrade: do not use
`--force` and do not patch the Deployment or upgrade `nico-prereqs` first.

```bash
helm upgrade flow ./helm/nico-flow \
  --namespace flow \
  --reset-then-reuse-values \
  --set global.image.repository="${NICO_IMAGE_REGISTRY}" \
  --set global.image.tag="${NICO_REST_IMAGE_TAG}" \
  --timeout 300s \
  --wait

kubectl rollout status deployment/flow -n flow --timeout=300s
```

On Helm 4, run the upgrade with the conflict flag instead:

```bash
helm upgrade flow ./helm/nico-flow \
  --namespace flow \
  --reset-then-reuse-values \
  --force-conflicts \
  --set global.image.repository="${NICO_IMAGE_REGISTRY}" \
  --set global.image.tag="${NICO_REST_IMAGE_TAG}" \
  --timeout 300s \
  --wait

kubectl rollout status deployment/flow -n flow --timeout=300s

kubectl get pods -n flow -l app=flow \
  --field-selector=status.phase!=Succeeded,status.phase!=Failed \
  -o jsonpath='{range .items[*]}{.metadata.name}{": "}{.spec.containers[*].name}{"\n"}{end}'
```

Helm replaces the old three-container Pod with a Flow-only Pod and deletes the
PSM and NSM Services. Stop and resolve or roll back any failed rollout. Before
continuing, every active Pod returned by the second verification command must
omit `psm` and `nsm`.

Then rerun the exact `setup.sh` invocation used for the site, with the same
environment, values files, site overlay, DPF choice, and other options. Setup
verifies the Deployment rollout and active Pods again before mutation. After
preflight and the Core phase completes or is skipped, it removes any remaining
legacy Vault tokens, policies, Secrets, and cluster-wide RBAC even when
`--skip-rest` is set. This cleanup revokes the legacy tokens with the Vault
root token, so it needs the site's Vault. Under `--skip-vault`, preflight
reports an error naming those legacy resources while they exist, before any
cluster change, and that error blocks the run even with
`--ignore-preflight-errors`; when it cannot
inspect the cluster for them, it warns instead,
and the cleanup script itself stops setup after the Core phase, before
deleting anything, if they turn out to exist. Run `setup.sh` one more time
with Vault installed to remove them, then install without it.

Upgrading `nico-prereqs` removes the retired ExternalSecret resources and may
garbage-collect their generated PSM/NSM database credential Secrets. The
Zalando Postgres operator retains the databases and users themselves for manual
rollback or recovery, but the chart no longer manages them or their
credentials. Retain any credentials needed for that recovery before choosing
the overwrite path.

## Upgrading from External Secrets Operator before 0.16.2

The `external-secrets` release installs the chart version pinned in
`helmfile.yaml`, which no longer serves `external-secrets.io/v1beta1`. A
`nico-prereqs` release installed alongside an earlier ESO records its
`ClusterSecretStore` and `ClusterExternalSecret` objects as `v1beta1`, and Helm
cannot upgrade a release whose recorded objects the API server no longer serves.

Before preflight or any cluster change, `setup.sh` stops when:

- the `external-secrets` release has a pending Helm operation;
- the installed `external-secrets` chart is older than 0.16.2 and the pinned
  chart is newer; or
- the installed `external-secrets` chart is newer than 0.16.2 and the
  `nico-prereqs` release still records `v1beta1` objects. Refer to
  [ESO already past 0.16.2](#eso-already-past-0162).

This check, and the Flow check in
[Upgrading deployments that bundled PSM and NSM](#upgrading-deployments-that-bundled-psm-and-nsm),
need `kubectl`, `helm`, and `jq` in `PATH`; `setup.sh` stops before them when any
is missing, and when it cannot read or parse either Helm release.

ESO 0.16.2 serves both `v1beta1` and `v1`, so upgrade to it first, keeping the
release's values. Before running the upgrade, verify that none of the ESO CRDs
still list `v1alpha1` in `status.storedVersions` (Kubernetes rejects removing a
version from a CRD while it remains in `storedVersions`):

```bash
kubectl get crd externalsecrets.external-secrets.io secretstores.external-secrets.io \
    clustersecretstores.external-secrets.io clusterexternalsecrets.external-secrets.io \
    -o jsonpath='{range .items[*]}{.metadata.name}{"\t"}{.status.storedVersions}{"\n"}{end}'
```

```bash
helm upgrade external-secrets external-secrets \
    --repo https://charts.external-secrets.io \
    --version 0.16.2 -n external-secrets --reset-then-reuse-values --wait --timeout 10m
```

Then rerun `setup.sh`. When the `nico-prereqs` release manifest still contains
`external-secrets.io/v1beta1` objects, phase 5 syncs `nico-prereqs` once before
the `external-secrets` sync, which rewrites them as `v1`, and syncs it again after
ESO is upgraded. A fresh install, or a `nico-prereqs` release that already
records `v1`, skips the extra sync.

### ESO already past 0.16.2

If ESO was upgraded past 0.16.2 before `nico-prereqs` moved to `v1`, do not
downgrade ESO: the newer chart may already have migrated the CRDs. Instead,
rewrite the API versions recorded in the `nico-prereqs` release with the
[helm-mapkubeapis](https://github.com/helm/helm-mapkubeapis) plugin. It adds a
new release revision whose manifest uses `v1`; it does not change the live
objects.

```bash
cat > eso-v1.yaml <<'EOF'
mappings:
  - deprecatedAPI: "apiVersion: external-secrets.io/v1beta1\nkind: ClusterSecretStore\n"
    newAPI: "apiVersion: external-secrets.io/v1\nkind: ClusterSecretStore\n"
    removedInVersion: "v1.0"
  - deprecatedAPI: "apiVersion: external-secrets.io/v1beta1\nkind: ClusterExternalSecret\n"
    newAPI: "apiVersion: external-secrets.io/v1\nkind: ClusterExternalSecret\n"
    removedInVersion: "v1.0"
EOF
helm plugin install https://github.com/helm/helm-mapkubeapis
helm mapkubeapis nico-prereqs --namespace nico-system --mapfile eso-v1.yaml
```

Confirm that `helm get manifest nico-prereqs -n nico-system` no longer
contains `external-secrets.io/v1beta1`, then rerun `setup.sh`.

## What gets deployed

```text
local-path-provisioner     (raw manifest - StorageClasses for PostgreSQL PVCs, and Vault PVCs when installed)
metallb                    (metallb/metallb 0.14.5 - LoadBalancer IPs via BGP or L2)
postgres-operator          (zalando/postgres-operator 1.11.0 - manages nico-pg-cluster)
cert-manager               (jetstack/cert-manager v1.17.1)
vault                      (hashicorp/vault 0.25.0, 3-node HA Raft, TLS - default; --skip-vault to opt out)
external-secrets           (external-secrets/external-secrets 2.9.0)
DPF stack (default — --skip-dpf to opt out, all in dpf-operator-system)
  ├── argo-cd               (argo/argo-cd 9.4.1)
  ├── kamaji                (ghcr.io/nvidia/charts/kamaji 1.4.0 - DPU cluster control planes)
  ├── maintenance-operator  (ghcr.io/mellanox/maintenance-operator-chart 0.3.0)
  ├── node-feature-discovery (nfd/node-feature-discovery 0.18.3)
  └── dpf-operator          (pinned NVIDIA/doca-platform submodule)
nico-prereqs               (this Helm chart - nico-system namespace)
NICo Core                  (../helm - nico-core.yaml values)
  ├── nico-api              (Deployment - gRPC/REST API, requires PostgreSQL, and Vault unless --skip-vault)
  ├── nico-bmc-proxy        (Deployment - authenticating Redfish proxy)
  ├── nico-dhcp             (Deployment - Kea DHCP, advertises hook params to DPUs)
  ├── nico-dns              (StatefulSet - authoritative DNS, per-pod LB VIPs)
  ├── nico-hardware-health  (Deployment, or StatefulSet with shards - hardware health collector)
  ├── nico-ntp              (StatefulSet - chrony, per-pod LB VIPs, on by default)
  ├── nico-pxe              (Deployment - HTTP PXE boot)
  ├── nico-ssh-console-rs   (Deployment - SSH console proxy)
  └── unbound               (Deployment - .forge zone DNS, opt-in)
NICo REST                  (../helm/rest/nico-rest)
  ├── nico-rest-ca-issuer   (ClusterIssuer - cert-manager.io)
  ├── postgres StatefulSet  (deprecated standalone DB, only while Temporal or Keycloak uses it)
  ├── keycloak              (dev OIDC IdP, nico realm - DB on nico-pg-cluster unless useHaPostgres resolves to false)
  ├── temporal              (temporal-helm/temporal, mTLS - DB on nico-pg-cluster unless useHaPostgres resolves to false)
  └── nico-rest             (API, cert-manager, workflow, site-manager - DB on nico-pg-cluster)
NICo Flow                  (../helm/nico-flow - task, policy, and automation service)
NICo REST site-agent       (../helm/rest/nico-rest-site-agent - StatefulSet, bootstrap via site-manager)
Observability (opt-in)     (observability/ - only with --with-observability; also standalone)
  ├── kube-prometheus-stack (prometheus-community 59.1.0 - Prometheus + Grafana, release `obs`)
  ├── loki                  (grafana/loki 5.15.0 - site-local log store)
  ├── tempo                 (grafana-community/tempo 2.2.3 - site-local trace store)
  ├── otel-agent            (opentelemetry-collector 0.106.0 - pod logs -> Loki, spans -> Tempo)
  └── otel-collector-gateway (optional, WITH_DPU=true - DPU OTLP/mTLS receiver)
```

## Consolidating Temporal/Keycloak onto nico-pg-cluster

> [!WARNING]
> The standalone `postgres.postgres` StatefulSet for Temporal and Keycloak is
> deprecated. Support for it will be removed in `2.5`. Sites still
> on it are highly encouraged to migrate to `nico-pg-cluster`. Refer to
> [Migrating an existing Site's data](#migrating-an-existing-sites-data).

The NICo REST API database moved onto the shared, Zalando-managed
`nico-pg-cluster` in #3081/#3182. Two values in `helm-prereqs/values.yaml`
decide where the Temporal and Keycloak databases live:

- `temporal.useHaPostgres`
- `keycloak.useHaPostgres` (the `keycloak` block also has a `namespace` field,
  refer to [Namespace caveats](#namespace-caveats))

| Value | Database |
| --- | --- |
| `auto` (default) | The databases are created in `nico-pg-cluster`, but their location is left unchanged for an existing Site. With `postgresql.enabled: false`, it means `false` unless the databases are already on an external or out-of-band PostgreSQL. |
| `true` | The databases live in `nico-pg-cluster`. |
| `false` | The databases live on the deprecated standalone StatefulSet. It keeps an existing Site there, but it can't move a Site back off `nico-pg-cluster`. |

`preflight.sh` resolves `auto` on every `setup.sh` run. It checks which
database Temporal's server config and the Keycloak Deployment point at, and
keeps them there. `setup.sh` only runs them on `nico-pg-cluster` or the standalone
StatefulSet. A workload on any other database host fails preflight, whatever
the value.

If Temporal or Keycloak isn't deployed, preflight uses the location `setup.sh`
recorded after its last deploy, in the `nico-workload-databases` ConfigMap in
the `postgres` namespace. A recorded standalone location only counts while the
StatefulSet or its volume is still there, because removing both removes the
data. Without a record, Keycloak's database is created in
`nico-pg-cluster`, since a missing Keycloak usually was never deployed. Temporal
is different, because REST always deploys it. If the `postgres` StatefulSet or
its `postgres-data-postgres-0` volume is still in the same namespace, Temporal's
database stays there, so no data is left behind. Otherwise it's created in
`nico-pg-cluster`.

With `postgresql.enabled: false`, the chart creates no `nico-pg-cluster`, so
the name refers to an external or out-of-band PostgreSQL. Refer to
[Using an external or out-of-band PostgreSQL](#using-an-external-or-out-of-band-postgresql).

Phase 7c only deploys the StatefulSet while either value resolves to `false`.
So a new Site only gets it when a value is set to `false`, or when
`postgresql.enabled` is `false` and the value isn't `true`. Check for `false`
in a `values.yaml` copied from an older Site. While either database stays on
it, preflight warns that it's deprecated, and `setup.sh` repeats the warning
at the end of the run.

When `postgresql.enabled` is `true` and the value isn't `false`, the
`nico-prereqs` chart creates the `temporal`, `temporal_visibility`, and
`keycloak` databases on `nico-pg-cluster` ahead of time. It also creates their `temporal.nico` and `keycloak.nico` users, and the
ESO `ClusterExternalSecret`s that sync their credentials. So an existing Site
on `auto` already has empty databases to migrate into.

These values only decide where the databases live, not whether Temporal or
Keycloak is deployed. `nico-rest-api.config.keycloak.enabled` in
`values/nico-rest.yaml` decides that for Keycloak. When it's `false`,
`setup.sh` ignores `keycloak.useHaPostgres`, because it doesn't deploy a
Keycloak that needs a database.

### Using an external or out-of-band PostgreSQL

With `postgresql.enabled: false`, the chart doesn't create `nico-pg-cluster`,
its databases, or the ESO `ClusterExternalSecret`s. When a value is `true`,
`setup.sh` still points Temporal or Keycloak at
`nico-pg-cluster.postgres.svc.cluster.local`, so that name has to reach a
PostgreSQL you provide, outside the cluster or deployed out of band. Flow
connects to the same hostname, and `setup.sh` doesn't override it.

Before you set a value to `true`, provision these yourself:

- The `temporal` and `temporal_visibility` databases, owned by a
  `temporal.nico` user with `CREATEDB`. Temporal's schema job runs
  `CREATE DATABASE` even when the database already exists.
- The `keycloak` database, owned by a `keycloak.nico` user.
- TLS on that PostgreSQL, because Temporal and Keycloak both connect with
  TLS.
- A `nico-temporal-pg-creds` Secret in the `temporal` namespace and a
  `nico-keycloak-pg-creds` Secret in `keycloak.namespace`. Each one holds its
  user's password under the `password` key.
- A `nico-pg-cluster` Service in the `postgres` namespace that reaches that
  PostgreSQL. `--external-name` takes a hostname outside the cluster, or the
  cluster DNS name of the Service an out-of-band PostgreSQL runs behind, for
  example:

  ```bash
  kubectl create service externalname nico-pg-cluster -n postgres --external-name db.example.com
  ```

Without the Secret, phase 7d or 7f stops after waiting `120s` for it.

With `auto`, a new Site stays on the standalone StatefulSet, and a Site whose
databases already run on that PostgreSQL stays there. Moving an existing
Site's data off the StatefulSet onto an external or out-of-band PostgreSQL
isn't supported in 2.4, because the migration script only copies into the
`nico-pg-cluster` the chart creates. Preflight stops `true` for such a Site,
so keep it on `auto`. Support is tracked in
[#7989](https://github.com/dsx-ai-factory/infra-controller/issues/7989).

### Migrating an existing Site's data

1. Run `setup.sh` on the release you're upgrading to, with both values on
   `auto`. It creates the users, databases, and `ClusterExternalSecret`s
   above, and it brings everything else up to date. So the run in step 3 has
   little left to change, which keeps the outage short. Then set
   `temporal.useHaPostgres: true`, `keycloak.useHaPostgres: true`, or both.
   `auto` isn't enough, because it leaves an existing Site's databases where
   they are.
2. Run `helm-prereqs/scripts/migrate-temporal-keycloak-db.sh` with
   `--db temporal`, `--db keycloak`, or `--db both`, to match the values you
   set to `true`. The default is `both`. The script refuses a workload that
   already uses `nico-pg-cluster`, so a repeated run can't overwrite its live
   data with the old copy. It scales the workloads to zero and dumps their
   databases from `postgres.postgres`. It then restores them into
   `nico-pg-cluster`. When every copy succeeds, it leaves a receipt in the
   `nico-workload-databases` ConfigMap. A new run clears the old receipt
   before it copies anything. This is a stop-the-world cutover.
   Temporal stops processing workflows and Keycloak stops serving logins from
   this step until step 3 brings them back, as
   [Why does the migration script leave things scaled down?](#why-does-the-migration-script-leave-things-scaled-down)
   explains.
3. Re-run `setup.sh`. Phases 7d and 7f point Temporal and Keycloak at
   `nico-pg-cluster` and scale them back up. Once both are on
   `nico-pg-cluster`, phase 7c stops applying the standalone StatefulSet. The
   StatefulSet keeps running with the old data until you remove it, as
   [Removing the standalone StatefulSet](#removing-the-standalone-statefulset)
   describes.

If step 3 fails before it repoints a workload, there are two ways forward:

- **Retry the cutover.** Leave every Deployment the script stopped at zero,
  fix the cause, and run `setup.sh` again. The receipt stays valid while those
  Deployments are untouched.
- **Abandon the cutover.** Set the value back to `auto`. For Temporal, roll
  its release back to the revision `helm history` lists as `deployed`, which
  restores its `postgres.postgres` config and replica counts:

  ```bash
  helm history temporal -n temporal
  helm rollback temporal <deployed-revision> -n temporal
  ```

  Scaling Temporal up by hand isn't enough, because a failed upgrade can
  leave its ConfigMaps on `nico-pg-cluster` without updating its
  Deployments. For Keycloak, scale it back to the replica count the script
  printed, for example
  `kubectl scale -n nico-rest --replicas=1 deploy/keycloak`.

  Either way the copy is now stale, so a later migration starts again from
  step 2. Leaving the value at `true` would stop the next `setup.sh` run on
  that stale receipt.

`preflight.sh` stops `setup.sh` from moving a database off the StatefulSet
before step 2 is done. When `true` would move it, preflight requires the
receipt from step 2. The Deployments the script stopped also have to be
unchanged since, because a restart, scale, or recreate in between means the
copy may be stale. Preflight also stops `false` from moving a database back
off `nico-pg-cluster`, since there's no supported reverse migration. Both
checks stop setup, even with `--ignore-preflight-errors`. `auto` never moves a
database, so these
checks only apply to `true` and `false`. `setup.sh` runs them again right
before phases 7d and 7f repoint Keycloak and Temporal, in case a workload was
restarted while the earlier phases ran.

### Why does the migration script leave things scaled down?

Scaling Temporal/Keycloak back up right after the dump/restore would resume
them against their *old* `postgres.postgres` configuration — they don't
repoint to `nico-pg-cluster` until the step-3 `setup.sh` run applies that
config. Any workflow activity or Keycloak login in that window would write to
`postgres.postgres` and be silently lost once `setup.sh` switches the
endpoint over. So the migration script leaves a successfully-migrated
workload at zero replicas, and step 3 is what brings it back up. A *failed*
migration is the exception: the script restores the original replica count
immediately, since nothing was cut over.

Preflight relies on this too. A workload that runs again before step 3 makes
the copy stale, so preflight asks for a new migration.

### Removing the standalone StatefulSet

`setup.sh` never deletes the standalone StatefulSet or its data. Once Temporal
and Keycloak both run on `nico-pg-cluster`, you can remove it.

1. Check that `setup.sh` recorded both on `nico-pg-cluster`. Keycloak has no
   entry when it isn't deployed.

   ```bash
   kubectl get configmap nico-workload-databases -n postgres -o jsonpath='{.data}'
   ```

   Also check that neither value is `false` in `values.yaml`. With `false`,
   the next `setup.sh` run stops in preflight until the value is `auto` or
   `true`.

2. Back up the old databases, in case you need them later.

   ```bash
   kubectl exec -n postgres postgres-0 -- pg_dumpall -U postgres > standalone-postgres.sql
   ```

3. Delete the StatefulSet and the resources that only serve it. Keycloak's
   legacy password Secret lives in `keycloak.namespace`, `nico-rest` by
   default.

   ```bash
   kubectl delete statefulset postgres -n postgres
   kubectl delete deployment adminer -n postgres
   kubectl delete service postgres adminer adminer-nodeport -n postgres
   kubectl delete configmap postgres-init -n postgres
   kubectl delete secret admin-creds -n postgres
   kubectl delete secret keycloak-legacy-db-creds -n nico-rest --ignore-not-found
   ```

4. Delete the volume. This removes the old data for good.

   ```bash
   kubectl delete pvc postgres-data-postgres-0 -n postgres
   ```

Don't delete the `postgres` namespace, and don't run `kubectl delete -k` on
`deploy/kustomize/base/postgres`. That kustomization includes the `postgres`
Namespace, which also holds `nico-pg-cluster`.

### Namespace caveats

- **Temporal's namespace is not configurable.** It's hardcoded `temporal`
  throughout `setup.sh` (TLS bootstrap, rollout waits, admintools execs) and
  in the vendored `temporal-helm/namespace.yaml` manifest, so there's no
  `temporal.namespace` value to set.
- **Keycloak's namespace is `keycloak.namespace`** (default `nico-rest`),
  consumed consistently by `setup.sh`, the ESO sync, and the migration
  script. It is **not** propagated automatically to
  `values/nico-rest.yaml`'s `nico-rest-api.config.keycloak.baseURL` /
  `externalBaseURL` (a hand-edited site value, not templated) — if you change
  it from `nico-rest`, update that hostname to match, or REST won't be able
  to reach Keycloak.
- **Set Keycloak's namespace in `keycloak.namespace`, not `KEYCLOAK_NS`.**
  ESO only syncs Keycloak's `nico-pg-cluster` credentials into
  `keycloak.namespace`. So when Keycloak uses `nico-pg-cluster`, preflight
  stops setup if the `KEYCLOAK_NS` environment variable names a different
  namespace.

## DPF

[DOCA Platform Framework](../docs/manuals/dpf.md) provisions managed-host DPUs
and installs **by default**, independently of whether site controller nodes
have DPUs. Use an unused IPv4 address for the DPU cluster VIP and make sure
it is reachable from the managed-host DPUs. The site controller interface
that carries it does not need to be a DPU interface.

To opt out, pass `--skip-dpf` to `setup.sh` and standalone `preflight.sh`, or
set `NICO_SKIP_DPF=true` or `NICO_INSTALL_DPF=false` for both commands.
`NICO_SKIP_DPF=true` takes precedence over `NICO_INSTALL_DPF`. Either
`--skip-dpf` or `--install-dpf` overrides the environment, and the last of the
two flags wins. When DPF is enabled, omitting either interface or VIP is a
preflight error, even if you skip Core and REST. An opt-out skips phase 5b and
its prerequisites; it does not uninstall an existing DPF operator. If deploying
Core without DPF, also verify `dpf.enabled = false` in your effective Core
configuration. Setup preserves explicit `dpf.enabled` settings and cannot
inspect an externally managed site ConfigMap.

When DPF is enabled, `setup.sh` installs the operator stack as phase 5b
(between the base infrastructure and NICo Core), then deploys Core once
with DPF enabled:

1. **Prerequisite operators** — Argo CD, Kamaji, maintenance-operator, and
   node-feature-discovery, using the versions in `helm-prereqs/helmfile.yaml`.
   Setup reuses cert-manager and local-path-provisioner from the base install.
   Kamaji's cold-start deadlock is broken automatically.
2. **Secrets** — `dpf-pull-secret` / `nico-pull-secret` (nvcr.io, from
   `NICO_DPF_NGC_API_KEY` / `NICO_DPF_NICO_NGC_API_KEY`), a generated
   `hbn-user-password`, and the Argo CD helm repository secrets.
3. **DPF operator** - installed from `deploy/charts/dpf-operator` in a
   `NVIDIA/doca-platform` checkout at the reviewed commit this repository
   pins. Two source paths enforce that commit: in a
   git checkout of this repository, the `helm-prereqs/doca-platform` git
   submodule (initialized automatically); from the packaged `nico-prereqs`
   chart, a shallow clone of the commit recorded in
   `helm-prereqs/doca-platform.pin`. On air-gapped or self-managed sites,
   `NICO_DPF_SRC=<clone>` overrides both with an operator-managed checkout.
   Keep it at the pinned commit: `setup.sh` installs whatever that checkout
   contains and only warns when its HEAD differs from the pin.
   The image (`NICO_DPF_IMAGE_REPO`, default `nvcr.io/nvidia/doca/dpf-system`)
   is set explicitly and pulls anonymously (the GA `nvidia/doca` images are
   public); set `NICO_DPF_IMAGE_PULL_SECRET` only for a private registry.
4. **Operator CRs** — `DPFOperatorConfig`, `DPUCluster` (keepalived VIP from
   `NICO_DPF_DPU_INTERFACE` / `NICO_DPF_DPU_CLUSTER_VIP`), and, when
   `NICO_DPF_METALLB_POOL` is set, the VIP LoadBalancer Service that makes the
   DPU cluster VIP routable. The `DPFOperatorConfig` carries the CoreDNS
   upstream: the Kea `nameservers` value unless `NICO_DPF_COREDNS_UPSTREAM` is
   set.
   Setup waits for a nonempty `status.version` that matches
   `status.targetVersion` and meets the applicable image-tag version floor.
   If the wait times out, setup stops before phase 6 and prints both versions.
   It also prints any conditions that are not `True`, such as
   `PreUpgradeValidationReady`, unless a prerelease of the release in the image
   tag holds the wait.
   Refer to [DPF images and registries](#dpf-images-and-registries).
5. **carbide-api enablement (phase 6)** — Core starts with `[dpf]` enabled and
   initializes the BFB, DPUFlavor, and DPUDeployment during that deployment.
   The `nico-api-dpf` Role is created via `nico-api.dpf.rbacCreate=true`. The API
   and DPF initialization on a fresh site succeed without the site-wide BMC root
   in `local_first` or `backend` mode. Core retries every 60 seconds until
   it publishes `bmc-shared-password`. Authoritative `local` mode requires version 0 before
   startup when v0 is current or the current target cannot be resolved.

When DPF is enabled, install `envsubst` on the machine running setup and set
`NICO_DPF_DPU_INTERFACE` and `NICO_DPF_DPU_CLUSTER_VIP`. Provide a resolver
for the DPU cluster CoreDNS through the Kea `nameservers` setting in the Core
values file or `NICO_DPF_COREDNS_UPSTREAM`. Setup writes the resolver into
the `DPFOperatorConfig`. Run setup again after changing the resolver.

Configure NGC authentication if you use the default private NICo DPUService
charts. For credential and mirror options, refer to
[DPF images and registries](#dpf-images-and-registries).

`NICO_DPF_BMC_ROOT_PASSWORD` is optional for a
DPF-enabled Core deployment. In `local_first` or `backend` mode, you can
[set the credential after installation](../docs/manuals/dpf.md#36-set-the-site-wide-bmc-root-credential).
Provisioning that uses the shared password waits for the credential. Leave the
variable unset when skipping DPF or Core; setup rejects it in either case. The DPF and RMS phases
each also need `git` and a record of their pinned commit: a git checkout of
this repository that records the submodule (`helm-prereqs/doca-platform` for
DPF, `helm-prereqs/nv-rms` for RMS), or, for DPF only, the
`helm-prereqs/doca-platform.pin` file that ships with the packaged
`nico-prereqs` chart. A source tarball of this repository also carries
`doca-platform.pin`, so it satisfies DPF; RMS has no pin file, so a tarball
(or a tarball from a revision before the pin file existed, for DPF) fails
`preflight.sh` before any phase runs. A phase drops
that requirement only when its local source override is set
(`NICO_DPF_SRC=<clone>` for DPF, `NICO_RMS_CHART=<clone>/helm` for RMS) or it
is skipped (`--skip-dpf` / `--skip-rms`). Per-host enablement is
controlled by `dpf_enabled` on expected machines
(defaults to true). See [docs/manuals/dpf.md](../docs/manuals/dpf.md) for the
full background, BF4 opt-in, proxy configuration, and troubleshooting.

On an upgrade, the backward-compatible `local_first` default continues to use
an existing backend-owned version 0 credential; no Secret migration is
required when `NICO_DPF_BMC_ROOT_PASSWORD` is unset. If it is set, setup creates
`nico-system/nico-bmc-v0-credentials`, configures it as the authoritative local
version-0 source, and deploys Core once. A later DPF-enabled Core deployment
reuses that Secret even when the variable is omitted. Declining the Core
deployment leaves the Secret untouched. A later non-DPF Core deployment
preserves the mount and local ownership only when the installed release already
uses this exact setup-managed configuration; a stray Secret is not adopted.
Supplying a different value fails rather than silently changing a credential
managed hardware may use. The Core chart hashes
its ConfigMap inputs into the pod template, so a changed site config rolls
`nico-api` even when the image tag is unchanged; an unchanged rerun does not
restart it.

For the setup-managed path, export the existing site-wide password before the
first run that should adopt local ownership:

```bash
export NICO_DPF_BMC_ROOT_PASSWORD=<existing-site-wide-password>
./setup.sh
```

setup captures and unsets the variable before running any child tool. After the
operator accepts Core deployment (or passes `-y`), it writes a sparse JSON
credential file with username `admin` into the persistent Secret, marks the
Secret as setup-managed, and passes the Secret mount and
`bmcSiteWideRootSource: local` directly to Helm. It never passes the password to
the admin CLI or places it in a command argument. These setup-provided Helm
flags take precedence over matching values in the Core values file.
The `admin` username preserves the former setup workflow. For a manually
managed file, use the site's BMC root account name instead.

To combine the BMC credential with other local credentials, such as UFM, manage
the credential-file Secret yourself instead. The file may contain only
`bmc_site_wide_root`, or include it alongside the other supported entries:

```bash
kubectl create namespace nico-system --dry-run=client -o yaml | kubectl apply -f -
credential_file="$(mktemp)"
trap 'rm -f "${credential_file}"' EXIT
read -rs -p 'Site-wide BMC root password: ' bmc_root_password && echo
printf '%s\n' "${bmc_root_password}" | \
  jq -Rn 'input as $password | {bmc_site_wide_root: {username: "root", password: $password}}' \
  > "${credential_file}"
unset bmc_root_password
kubectl create secret generic nico-static-credentials -n nico-system \
  --from-file=credentials.yaml="${credential_file}" \
  --dry-run=client -o yaml | kubectl apply -f -
rm -f "${credential_file}"
trap - EXIT
```

Then add the existing Secret to the `nico-api` values in
`values/nico-core.yaml` (or the file passed to `--core-values`):

```yaml
nico-api:
  credentials:
    bmcSiteWideRootSource: local
    file:
      existingSecret:
        name: nico-static-credentials
        key: credentials.yaml
```

Both the Secret and the `existingSecret`/`bmcSiteWideRootSource: local` values
must be in place before phase 6. The pod cannot mount a missing Secret. Creating
the Secret after installation is not sufficient by itself; also update the Core
values and roll out Core so the file is mounted and local ownership is enabled.
Do not also set `NICO_DPF_BMC_ROOT_PASSWORD` when the Core values name a
different credential-file Secret; setup fails rather than replacing or hiding
that operator-managed file.
The file then remains watched. Before any managed device uses version 0, a
Secret update can supply or correct it without restarting Core. After ingestion
starts, keep version 0 unchanged: replacing only the source value does not
update BMC hardware or convergence records. Subject to the environment source's
higher precedence, `bmc_site_wide_root` is authoritative over the same
unversioned entry in Vault or Postgres. API add/delete operations for version 0
are rejected in this mode, and a Vault import excludes that path. Use
coordinated BMC rotation to advance to version 1 or later in the persistent
backend. On DPF sites, follow the
[shared credential rotation procedure](../docs/manuals/dpf.md#rotate-a-dpu-that-uses-the-shared-secret)
before staging a new target.
The file schema has no versioned BMC root key. Use a Secret, not a ConfigMap,
for this credential. See
[Credential Sources](../docs/configuration/credential-sources.md) for precedence
and mutation behavior.

With DPF enabled, local mode requires the local v0 entry before Core starts on
fresh and existing sites whenever v0 is current or the current target cannot be
resolved. `local_first` and `backend` may start while the credential is absent.
Registration that uses the shared password waits for
`dpf-operator-system/bmc-shared-password`. On a transient rotation-target read
failure, a present local v0 permits startup and retry. NICo creates the shared
Secret once and keeps its value. If the local v0 entry is lost, restore the
original value. For rotation, follow the
[DPF shared credential rotation](../docs/manuals/dpf.md#rotate-a-dpu-that-uses-the-shared-secret).

Each `setup.sh` run removes the obsolete `dpf-set-bmc-root` Job and its
`dpf-bmc-root-pw` and `dpf-admincli-cert` Secrets before installing DPF. This
cleans credentials left if an older two-phase setup process was terminated
before its exit handler ran.

Teardown is part of `clean.sh` (step 1b); `health-check.sh` gains a DPF
section automatically when the stack is present.

With `--skip-dpf`, setup preserves an explicit `dpf.enabled` value in the Core site or custom base configuration. When neither sets the value, setup adds `enabled = false` to the Helm-managed site configuration or, if the site ConfigMap is external, to a nonempty custom base. It retains other DPF settings. Preflight validates the rendering before the deployment phases. It requires Python 3.11 or later, or the `tomli` package, in the Python environment that provides PyYAML.

With `siteConfig.enabled: false`, you [manage the mounted site ConfigMap externally](../docs/configuration/secrets-storage.md). The mounted site TOML takes precedence over the base. With an external ConfigMap and no custom base, setup leaves the values as supplied, and Core defaults to `true` if the site TOML omits `dpf.enabled`. On a site without DPF, verify that the effective `dpf.enabled` is `false`.

### DPF images and registries

A DPF-enabled site pulls from three image/chart sources with different defaults:

- The **DPF operator image** and the **public DOCA services** (`dts`,
  `doca-hbn`, plus the DPF operand charts) default to **public NVIDIA NGC
  (`nvidia/doca`)** and pull **anonymously** — no registry, key, or mirror.
- The **NICo DPUService images** (`dpu-agent`, `dhcp-server`, `fmds`,
  `otelcol`) default to the **private `carbide-dev` registry**
  (`nvcr.io/0837451325059433/carbide-dev`) and **require credentials** —
  `nico-pull-secret`, created by setup.sh from `NICO_DPF_NICO_NGC_API_KEY` (an
  NGC key with carbide access). Sites without that access **must build and push
  these to their own registry** (below).

For air-gapped sites, or to keep everything in the one registry you already push
Core/REST to (`NICO_IMAGE_REGISTRY`), mirror or build each source into your
registry and point setup.sh at it.

| Source | What it is | Default | Point at your registry |
|---|---|---|---|
| **DPF operator image** | `dpf-system` - the operator setup.sh installs | `nvcr.io/nvidia/doca/dpf-system:$NICO_DPF_IMAGE_TAG`, **public, anonymous** | `NICO_DPF_IMAGE_REPO` + `NICO_DPF_IMAGE_TAG` + `NICO_DPF_IMAGE_PULL_SECRET` |
| **DOCA operand/service charts** | Charts the operator deploys onto DPUs (DTS, DOCA-HBN, multus, flannel, sriov, ovs-cni, …) via Argo CD | Public NGC `nvidia/doca` helm repo, anonymous | `NICO_DPF_HELM_REPO_OCI` / `_HTTPS` / `_CARBIDE` (the Argo CD repo URLs) |
| **NICo DPUService images** | NICo's own DPU-side services (`dpu-agent`, `dhcp-server`, `fmds`, `otelcol`) built from `bluefield/` | **Private** `nvcr.io/0837451325059433/carbide-dev`, needs `nico-pull-secret` | Build/push to your registry (below), then set `[dpf.services.*]` in the site config |

**1. DPF operator image (self-built or mirrored).** The GA image is public and
pulls anonymously. The default needs nothing. To mirror the image,
run the following from the repository root. The version reader requires Python
3.11 or later, or Python 3 with the `tomli` package installed.

```bash
MIRROR_DPF_IMAGE_REPO="<your-registry>/dpf-system"
DPF_VERSION="$(python3 helm-prereqs/read-dpf-version.py)" &&
DPF_TAG="v${DPF_VERSION}" &&
docker pull "nvcr.io/nvidia/doca/dpf-system:$DPF_TAG" &&
docker tag "nvcr.io/nvidia/doca/dpf-system:$DPF_TAG" "$MIRROR_DPF_IMAGE_REPO:$DPF_TAG" &&
docker push "$MIRROR_DPF_IMAGE_REPO:$DPF_TAG" &&
export NICO_DPF_IMAGE_REPO="$MIRROR_DPF_IMAGE_REPO" NICO_DPF_IMAGE_TAG="$DPF_TAG"
```

For a self-built operator image, set the doca-platform build `TAG` to a plain
version at or above the version in `dpf-versions.toml`, for example
`TAG=v30.0.0`. The operator reports its build `TAG` as
`DPFOperatorConfig.status.version`, and NICo stops at startup when that version
is below the minimum. The upstream default `TAG` is `v0.1.0`. A tag with a
suffix ranks below the plain version. For a minimum of `30.0.0`, NICo rejects
`v30.0.0-rc.4` and `v30.0.0-latest-stable`.

In phase 5b, `setup.sh` waits for a nonempty `DPFOperatorConfig.status.version`
that matches `status.targetVersion`. If that version and `NICO_DPF_IMAGE_TAG`
both start with a release, setup also checks the image tag's release floor.
A prerelease of the release in the tag meets the floor when the tag carries
that same prerelease. Start a custom tag with the release of the build `TAG`,
for example `v30.0.0-site1`.

With an image tag such as `latest` that has no release prefix, preflight skips
the upgrade source check and phase 5b uses only the two status fields. An
existing matching pair can pass before the operator records a new target.
This can also happen with a release-prefixed tag if the previous version already
meets the floor. Setup uses a 10-minute polling deadline and stops before
deploying Core if the wait times out.

If the wait times out, setup prints both versions and any conditions that are
not `True`. The exception is a reported prerelease of the release in the tag
that the tag does not carry, such as `v30.0.0-rc.4` for the tag `v30.0.0`, when
the operator has recorded no other target. That version does not meet the
floor, and setup prints the remedy instead of the conditions. Setting the tag
to that prerelease ends the wait, but it does not change the minimum that NICo
checks at startup. Use an operator image built with a plain release `TAG`
instead. Push it under an image tag that the cluster has not run, so that the
rerun replaces the running operator pod, and set `NICO_DPF_IMAGE_TAG` to that
tag.

Set `NICO_DPF_IMAGE_PULL_SECRET` **only** for a private registry — attaching a
registry-scoped secret to the public `nvidia/doca` pull makes nvcr.io return
403 (the credential can't be entitled to `nvidia/doca`), and kubelet does not
fall back to anonymous. `setup.sh` passes the name to the operator chart and
creates pull Secrets only for `nvcr.io`, so a Secret for a private mirror must
already exist in `dpf-operator-system`.

**2. NICo DPUService images (built from this repo).** These are NICo's own
DPU-side services and belong in the same registry as Core/REST. Build and push
them with the `bluefield/` cargo-make targets, overriding the registry/tag:

```bash
cd bluefield
export CARBIDE_IMAGE_REGISTRY=<your-registry>     # default nvcr.io/nvidia/carbide
export DPU_AGENT_PKG_VERSION=<tag>                # the image tag
cargo make docker-build-all      # builds forge-dpu-agent, forge-dhcp-server,
                                  # carbide-fmds, forge-dpu-otel-agent, otelcol-contrib (arm64)
cargo make helm-package-all       # packages the matching DPUService charts
# then docker push / helm push each to <your-registry>
```

Then point carbide-api at them by adding `[dpf.services.<svc>]` blocks to the
site config (`nicoApiSiteConfig` TOML) with `helm_repo_url`, `helm_chart`,
`helm_version`, `docker_repo_url`, and `docker_image_tag` for each of `dts`,
`doca_hbn`, `dpu_agent`, `dhcp_server`, `fmds`, `otel`. Unset entries fall back
to the built-in defaults (public NGC for `dts`/`doca_hbn`; private `carbide-dev`,
needs `nico-pull-secret`, for `dpu_agent`/`dhcp_server`/`fmds`/`otel`). See
[docs/manuals/dpf.md](../docs/manuals/dpf.md) §3.5 for the full `[dpf.services]`
schema. `docker_image_pull_secret = "nico-pull-secret"` (created by setup.sh
from `NICO_DPF_NICO_NGC_API_KEY`) authenticates pulls of the private NICo
images.

**3. DOCA / NICo service charts (mirrored).** The operator pulls its
operand/service helm charts through Argo CD using the three Argo CD repository
Secrets. Their URLs must match the `helm_repo_url` carbide-api requests per
`[dpf.services.*]` (defaults in `crates/api-core/src/dpf_services.rs`). To pull
from your mirror instead, override the repo URLs **and** the matching
`[dpf.services.*].helm_repo_url`:
`NICO_DPF_HELM_REPO_OCI` (default `nvcr.io/nvidia/doca`),
`NICO_DPF_HELM_REPO_HTTPS` (default `https://helm.ngc.nvidia.com/nvidia/doca`),
`NICO_DPF_HELM_REPO_CARBIDE` (default the private
`https://helm.ngc.nvidia.com/0837451325059433/carbide-dev`, where the NICo
DPUService charts live).

> **Version.** The DPF version is the `helm-prereqs/doca-platform` submodule
> pin, mirrored in `helm-prereqs/doca-platform.pin` for
> the packaged chart - it selects the doca-platform chart/CRDs to install, and
> `NICO_DPF_IMAGE_TAG` defaults to the version in `dpf-versions.toml`. Version bumps are commits
> in this repo that move the submodule and the pin file together, not an
> environment variable. When `NICO_DPF_SRC` is set, the installed chart/CRDs
> come from that checkout instead; `setup.sh` warns, but does not stop, when
> its HEAD differs from the pin. Keep your
> mirrored/self-built artifacts on the same version, or set `NICO_DPF_IMAGE_TAG`
> explicitly when they diverge.

[`dpf-versions.toml`](dpf-versions.toml) defines NICo's minimum supported DPF
version and setup's default operator image tag. Use a semantic version without
a leading `v` or build metadata. Updating it requires rebuilding
NICo. Keep the source chart pin and image compatible. Changing the file does not
advance the source pin. During a DPF upgrade, use the commit in
`crates/dpf/Makefile.toml` for the submodule and packaged `.pin` file. Review
the prerequisite charts and values. Update `_DPF_PINNED_LINE` in `preflight.sh`
and the version that the DPF simulator reports. The helm-prereqs tests fail
when either differs from this file. Also set `_DPF_UPGRADE_SOURCE_LINE` in
`preflight.sh` to the release line of `LastReleasedDPFGAVersion` in the new DPF
release. No test checks that value. Rerun setup to install or upgrade DPF
through Helm.

An installed DPF must be on v26.8.x or v30.0.x before this setup upgrades it.
With the default image tag, or another tag on the v30.0 release line, preflight
reports any other version as an error. Do not pass `--ignore-preflight-errors`
for this error. The same check reports a warning when preflight cannot read
the installed version, when the `DPFOperatorConfig` has no `status.version`,
and when `status.version` is a prerelease of the image tag, such as
`v30.0.0-rc.4` for the tag `v30.0.0`.
Refer to [DPF Upgrade Source](../docs/manuals/upgrade.md#dpf-upgrade-source).

## DPU compatibility DNS (`.forge` zone) — REQUIRED for DPU bring-up

Existing DPU agent binaries deployed in the field are hardcoded to resolve a
handful of legacy hostnames in the `.forge` zone:

| Hostname | Port | Used by | Points at |
|---|---|---|---|
| `carbide-api.forge` | 443 | DPU agents, CLI, PXE, DHCP — gRPC/TLS to NICo API | `nico-api` external VIP |
| `carbide-pxe.forge` | 80 | DPU agents (hardcoded in agent binary) — HTTP boot artifacts | `nico-pxe` VIP |
| `carbide-static-pxe.forge` | 80 | Scout loader and update checker fallback; refer to [Static Boot Asset Server](../docs/configuration/dns-service-endpoints.md#nico-static-pxenico---static-boot-asset-server) | `nico-pxe` VIP |
| `carbide-ntp.forge` | 123 | DPU-local DHCP NTP fallback | Reachable site NTP addresses or assigned bundled NTP VIPs: A records for IPv4 and AAAA records for IPv6, for each fallback family in use |
| `unbound.forge` | 53 | DPUs (distributed via DHCP option 6) — DNS | unbound VIP |
| `otel-receiver.forge` | 443 | otel-collector sidecars — gRPC/TLS | otel receiver VIP |
| `socks.forge` | 1888 | DPU extension services (hardcoded in agent binary) | socks VIP |

Per the
[dual-deployment compatibility plan](../helm/README.md#migrating-from-kustomize),
these names stay hardcoded in the binary for now. The deployment is
responsible for resolving them. Two ways to do that:

### Option A — built-in unbound (recommended for new sites)

1. In `values/nico-core.yaml`, enable the `unbound` block and uncomment the
   `localData:` example. Each entry takes a `name` and an `addresses` list —
   use the assigned bundled service VIPs for those services. For
   `carbide-ntp.forge`, use reachable site NTP addresses or assigned bundled
   NTP VIPs for each DPU-local fallback family in use. IPv4 addresses render
   as A records and IPv6 addresses as AAAA records. Bundled service VIPs
   must match their `loadBalancerIPs` annotations; site NTP addresses need
   not match an annotation.
2. Assign an IPv4 MetalLB VIP to unbound itself and advertise it through
   DHCP option 6. Add it as another `externalService` entry the same way.
   IPv6 resolver addresses use DHCPv6 option 23 instead. For IPv6-only or
   dual-stack resolver VIPs, refer to
   [Unbound External Services](../docs/configuration/dns.md#unbound-external-services)
   for address-family settings, IPv4 defaults, and Service update restrictions.
3. Re-run `setup.sh`. The chart deploys unbound with the `.forge` zone
   pre-populated; DPUs reach it via DHCP-served DNS.
4. Verify with `helm-prereqs/health-check.sh` — the `.forge DNS Endpoint
   Reference` section reports per-record status.

### Option B — external DNS

If your site already has DNS infrastructure for the OOB management network,
serve the `.forge` zone there. Point service hostnames at their assigned
bundled VIPs in `values/nico-core.yaml`. For `carbide-ntp.forge`, use reachable
site NTP addresses or assigned bundled NTP VIPs: A records for the DPU-local
IPv4 fallback and AAAA records for the DPU-local IPv6 fallback, for each
family in use. The cluster has no opinion on which DNS server provides the
records; only that the DPUs can resolve them.

The stock DPU agent resolves `carbide-pxe.forge` at startup. Its default API
hostname is `carbide-api.forge`. If the `carbide-ntp.forge` lookup fails,
the agent logs the error and continues startup. Its local DHCP server then has no NTP
addresses from DNS. It can still advertise addresses from `siteConfig.ntp_servers`.

### TLS cert SAN coverage (paired with the DNS records above)

Once DNS resolves `carbide-api.forge` to the nico-api VIP, the TLS handshake
still has to validate the server cert against that hostname. The chart's
default cert SAN list only covers `nico-api.<release-ns>.svc.cluster.local`
and the short DNS name — connections to `carbide-api.forge` would fail TLS
verification. To accept the legacy hostnames, add them to
`certificate.extraDnsNames` for each affected chart in
`values/nico-core.yaml`:

| Chart | Required extraDnsNames |
|---|---|
| `nico-api` | `carbide-api.forge`, `carbide-api.forge-system.svc.cluster.local`, plus the external hostname clients use (matches `nico-api.hostname`) |
| `nico-pxe` | `carbide-pxe.forge`, `carbide-static-pxe.forge`, `carbide-pxe.forge-system.svc.cluster.local` |

The example `values/nico-core.yaml` in this directory has these entries
pre-populated under each chart's `certificate.extraDnsNames` block. They're
issued by the site issuer that `nico-prereqs` sets up in Phase 5
(`vault-nico-issuer`, or `site-issuer` with `--skip-vault`) and rotated on the
usual cert-manager schedule.

If you're migrating from an existing forged-kustomize site and want the
DPUs already in the field (which have certs in the `forge.local` trust
domain) to keep authenticating, also override `global.spiffe.trustDomain` to
`forge.local` in your values. See the
[upgrading guidance](../helm/README.md#upgrading) for the in-place upgrade
caveats.

## Health check

After setup completes, run the read-only health check from the repo root:

```bash
helm-prereqs/health-check.sh
```

The script auto-detects the Core, Vault, Postgres, cert-manager, External
Secrets, MetalLB, and Contour/Envoy namespaces. Contour is optional, so its
checks are skipped when no `contour-contour` Deployment is found. Vault is
optional too: on a site installed with `--skip-vault`, the Vault checks are
reported as skipped, as [Health check and teardown](#health-check-and-teardown)
describes, while a `vault` namespace without the Vault StatefulSet fails as a
partial install. Override namespace detection if your deployment uses
non-default namespaces:

```bash
NICO_NS=nico-system \
VAULT_NS=vault \
POSTGRES_NS=postgres \
CERT_MANAGER_NS=cert-manager \
ESO_NS=external-secrets \
METALLB_NS=metallb-system \
CONTOUR_NS=projectcontour \
helm-prereqs/health-check.sh
```

It checks component readiness, PostgreSQL health, Vault health when Vault is
installed, required secrets and certificates, External Secrets sync status,
LoadBalancer VIP assignment, and basic in-cluster connectivity. Failures exit non-zero; warnings and skipped
probes are reported without failing the run.

## Manually Renewing the Site Agent Temporal certificate

The Site Agent connects to Temporal with a client certificate from Site Manager
that is valid for `90` days, and the cloud worker renews it automatically. Once
the certificate is within `10` days of expiry, the daily `rotate-certs-and-otps`
workflow in the Temporal `cloud` namespace rolls the Site's OTP. The Site Agent
then uses the new OTP to download a new certificate.

Only renew the certificate by hand if that automated rotation failed, such as
when:

- a `rotate-certs-and-otps` run fails for the Site
- `RotateTemporalCertAccessOTP` fails in the Site's Temporal namespace
- the certificate has already expired, so the Site Agent can no longer reach
  Temporal to receive a new OTP

Renewing by hand restarts the Site Agent, and rolling the OTP while an automated
rotation is in progress makes that rotation fail.

To renew it, run this from the repo root with the Site's cluster as the current
kubeconfig context:

```bash
helm-prereqs/renew-site-agent-temporal-cert.sh --dry-run
helm-prereqs/renew-site-agent-temporal-cert.sh
```

The script finds the namespace that holds the `nico-rest-site-agent-config`
ConfigMap and reads the Site ID from its `CLUSTER_ID`. It stops if that ID does
not match the registration Secret the Site Agent mounts (`site-registration` by
default), or if the current context cannot patch that Secret, delete the Site
Agent pod, and port-forward. It reaches Site Manager through a port-forward on a
free local port and verifies its certificate against the CA and `creds-url` host
in the registration Secret, as bootstrap does. It then rolls the Site's OTP,
writes the new OTP to the registration Secret, and restarts
`nico-rest-site-agent-0` twice: once to download the new certificate and once to
load it. It succeeds when the Site Agent logs that its Temporal worker started.

`--dry-run` reports the certificate expiry and Site Manager bootstrap state
without changing anything, and `--yes` skips the confirmation prompt. Set
`REST_NS` to skip namespace detection, for example when more than one namespace
runs a Site Agent. Set `SITE_MANAGER_CLIENT_NS` when the `nico-rest` install is
in a different namespace from the Site Agent: the script reads the operator
identity from there and port-forwards into it, while what it does to the Site
Agent stays in `REST_NS`. It needs `kubectl`, `curl`, `openssl`, and `python3`.

## Teardown

> **This destroys PostgreSQL data, and Vault data when Vault is installed.** `reclaimPolicy: Retain` protects
> those volumes from pod restarts and scaling, not from `clean.sh` — teardown
> deletes the PVs either way, and the final step makes the on-disk state match.
> There is no undo. `SKIP_HOSTPATH_SWEEP=true` leaves `Retain` volume data on
> disk but still deletes the PVs. Check `kubectl config current-context` first.

```bash
./clean.sh
```

Removes all components in reverse dependency order: NICo REST → NICo Core → helmfile releases → CRDs → namespaces → PVs → local-path-provisioner → host-directory sweep.

Contour is the exception: `clean.sh` removes it only when NICo installed it. It
checks for the `app.kubernetes.io/part-of: nico` label from
`operators/values/contour.yaml`, because `contour` in `projectcontour` is
upstream Contour's default release name and namespace and so cannot distinguish
the two. An unlabelled Contour keeps running, along with its namespace,
IngressClass, and RBAC.

The final step reclaims the on-disk PV data under `/opt/local-path-provisioner`
on every node. `local-path-persistent` PVs use `reclaimPolicy: Retain`, so their
directories are not removed automatically; `clean.sh` flips them to `Delete` and
lets the provisioner reclaim them, then sweeps directories orphaned by earlier
runs. The sweep schedules one short-lived pod per node in `kube-system` and
removes a `pvc-*` directory only when the namespace encoded in its name belongs
to this stack *and* no live PV matches it — directories for PVs that still exist,
and anything else on the shared host path, are left alone. Tune with:

| Variable | Default | Purpose |
| --- | --- | --- |
| `CLEAN_SWEEP_IMAGE` | `busybox:1.36` | Sweep pod image — set to a mirrored image on air-gapped clusters |
| `SKIP_HOSTPATH_SWEEP` | `false` | Set to `true` to leave the host directories of `Retain` volumes on disk. The PVs are still deleted. It cannot preserve `Delete`-policy volumes (the plain `local-path` class): those are reclaimed by the provisioner when their namespace goes away, before this step runs |
| `LOCAL_PATH_DIR` | read from the cluster | Provisioner host path. Normally taken from the `local-path-config` ConfigMap, or a surviving PV; set this when re-running against a cluster where the provisioner is already gone and nodes use a non-default `nodePathMap` |
