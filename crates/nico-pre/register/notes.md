# Register notes

One section per register entry, headed by the entry's id as `register/decisions.yaml` spells it.
`nico-pre site-def --fill` prints the section when the provider asks for help on that decision
(`?` at the prompt). Edit freely; a test keeps every heading a register id.

## staging-host

One host inside the site network that engineers SSH into, from which they SSH to every other server,
and on which setup.sh runs. This entry also fixes the site's connectivity mode, which later entries
refer to. The staging host runs setup.sh, preflight.sh, and the control-plane-dpu scripts. It needs
these tools installed: - kubectl - helm - helmfile - jq - python3 with PyYAML; Python 3.11 or the
tomli package when the site uses the KMIP provider setup.sh reads git trees from this host's disk,
so they must be present for every run and rerun: - the infra-controller checkout that contains
`helm-prereqs/` - its nv-rms chart submodule - the doca-platform clone at the pinned tag, with its
`.git` directory; setup.sh installs the DPF operator chart from this clone In a connected site
these trees are cloned on the staging host. In an air-gapped site they are cloned and packaged on
the outside build host and brought in, by scp through the jumphost when a transfer path exists, or
on physical media when the staging host itself is disconnected. Images are not brought here; they go
to the registry host. In either air-gapped mode, everything the site cannot fetch is packaged
outside and brought in: the NICo images, the DPF images and the three DPF Helm repositories, the
doca-platform clone, the infra-controller checkout with its nv-rms submodule, the seven prerequisite
charts helmfile pulls (jetstack, hashicorp, external-secrets, zalando postgres-operator, metallb,
argo, nfd), the operator images those charts reference, the helper images (busybox, vault, kubectl,
chrony, keycloak, cfssl, alpine, nodelocaldns), the helmfile binary, and the BFB or BF4 ISO with the
DOCA packages. Mirror knobs exist only for the preflight image, DPF, and RMS:
`PREFLIGHT_CHECK_IMAGE`, `CLEAN_SWEEP_IMAGE`, `NICO_DPF_IMAGE_*`, `NICO_DPF_HELM_REPO_*`,
`NICO_DPF_SRC_DIR`, `NICO_RMS_CHART`. The operator charts and helper images are hard-coded in
`helmfile.yaml` and `operators/values/*` and must be pre-staged by hand (book, "Air-gapped
deployments"). Two details: a staged doca-platform clone must keep its `.git` directory and sit at
the pinned tag, because setup.sh installs the operator chart from `deploy/charts/dpf-operator`
inside it; and `NICO_DPF_IMAGE_PULL_SECRET` is set only for a private DPF mirror, since a pull
secret against public NGC causes 403s. The Helm deployment needs to pull charts at run time.
helmfile fetches the seven prerequisite charts from their upstream HTTPS repositories while setup.sh
runs, so an air-gapped staging host must be able to reach a chart mirror or be given the chart
archives beforehand. The repository documents neither path. setup.sh also downloads the helmfile
binary from GitHub when it is not already installed, so install it in advance. In a connected site
the build host and the staging host can be one machine. There is one staging host per provider, and
it serves all of that provider's sites. The mode also decides whether NVIDIA sources are reachable
from inside the site. Connected: the cluster and the build host reach nvcr.io, helm.ngc.nvidia.com,
content.mellanox.com, and GitHub. Either air-gapped mode: nothing inside the site reaches them, and
every image, chart, and download lands on the registry host or the staging host first. Where the
NICo images come from is the next entry.

Support: 4 None for the host and its tools; 1 setup.sh flag for the preflight, DPF, and RMS mirror
knobs; 4 None for the operator charts and helper images

## external-registry-access

Connected sites only; the Staging host entry's air-gapped options imply Not applicable. NICo has no
proxy knob for the host cluster: the generic components (Vault, Postgres operator, MetalLB, cert-
manager, Argo CD, Kamaji, the DPF operator) are pulled by containerd on the provider's own
Kubernetes nodes, which NICo never configures, and setup.sh, preflight.sh and the prereqs chart
carry no proxy setting. The DPUs are the exception because NICo and DPF own their OS, so
`[dpf.proxy]` is the only proxy knob NICo has; Proxied with DPF enabled therefore expects that
table. Makes the egress intent explicit so a missing or stray proxy is caught rather than discovered
at the first pull. With DPF the same answer covers the DPU network, which absorbed the former "DPU
egress for image pulls (DPF)" entry on 2026-11-06. Two kinds of DPU pull, only one of them egress:
the four NICo services always come from the provider registry over the DPU OOB network, internal
reach that is checked in every option, with the registry CA trusted by containerd on every DPU
(Registry TLS certificate entry); the generic set is external, dts and doca-hbn images from the
public `nvidia/doca` on nvcr.io and the DPU system pods (Multus, Flannel, SR-IOV plugin, OVS CNI,
NVIPAM, chain controllers) whose charts come from `nvidia/doca` and whose images sit on ghcr.io,
docker.io and registry.k8s.io. The Helm charts are pulled by Argo CD on the host cluster and belong
to the registry entries; the BFB or BF4 ISO is fetched by the host cluster too. `[dpf.proxy]`
renders a containerd drop-in into the DPUFlavor that sets `HTTPS_PROXY` only, so plain-HTTP
registries bypass it; `no_proxy` is empty by default and must name the registry host, the DPU
cluster VIP and the host API VIP; the drop-in is part of the flavor hash, so adding or changing it
after first start reprovisions every DPU and needs a carbide-api restart. A connected site may still
mirror the generic DPU images: that is read from the values, not asked, dts and doca_hbn
`docker_repo_url` under the provider registry and `DPFOperatorConfig` per-component `image`
overrides, which the vendored CRD at the v26.4.0 pin accepts for every system component but NICo's
template does not expose (manual edit or patch, a tooling gap)

Support: 4 None for the host cluster; 2 values file for `[dpf.proxy]`

## source-of-the-nico-images

NICo publishes no assets; every provider builds from source (Andrew Wrenn, 2026-11-06). On NGC the
NICo images exist only in the carbide-dev and carbide spaces of the NICo org, both refusing
anonymous pulls, while the public `nvidia/doca` catalogue carries DOCA and DPF only; the code
default and the helm-prereqs README still point DPF at carbide-dev. The NICo images are the
provider-facing image set: the Core and REST images (REST includes Flow and the site agent), the
boot-artifact images for x86_64 and aarch64 together with the machine-validation image, the RMS
image `nvcr.io/0837451325059433/rms-dev/rms-api`, and the carbide-dev chart repository with the NICo
DPUService images. The boot-artifact images are not optional: they populate the volume nico-pxe
serves, and without them DPU and host HTTP boot return 404 and the machine falls back to its local
OS; the values file ships the list empty and preflight only warns. Everything else NICo fetches from
NVIDIA is public and needs no credential: the DPF operator images, the two `nvidia/doca` chart
repositories, the BFB, the HBN container and its config bundle, and the doca-platform clone. The
sources of all four families are public (infra-controller and nv-rms on GitHub); the helm-prereqs
README says most sites build RMS. Per provider. Pulled from NGC needs a connected site; an air-
gapped site fills the provider-run registry from the outside build host. Validating the build that
fills the registry is the Build host entry's concern. A later site of the same provider reuses the
first site's registry host and build host

Support: 1 setup.sh flag

## build-host

Needed whenever the site controllers carry DPUs, since the CP-DPU ISO is built here, and whenever
NICo images are built from source, which is every provider since NICo publishes no assets. Where it
stands is a site-plan fact, not graded: inside the site, possibly the staging host, in a connected
site; outside the site with internet access in an air-gapped site. Answering No with DPUs in the
site controllers means the ISO is built unvalidated. Ubuntu 24.04 only for the CP-DPU toolchain;
macOS unsupported. Rust and Go toolchains, cargo-make, Docker for images. Needs internet for source,
BFB, and DOCA packages, which is why an air-gapped site places it outside. In an air-gapped site it
is also where the git clones the staging host needs are made. Its outputs land on the registry host
(images) and on the staging host (ISO, clones). The CP-DPU inputs, the BFB, the DOCA packages, and
the HBN container with its config bundle, are fetched here by `download-build-dpu-artifacts.sh`,
either in one step with the build or pre-downloaded first, which the CP-DPU README recommends for
many sites; the ISO reaches each site controller's BMC as virtual media or as a ZIP. Transient; can
be reclaimed after the install. One per provider

Support: 4 None

## provider-run-registry-host

Permanent, one per provider. Implied to provider-run by either air-gapped mode and by images built
by the provider. This group of entries owns everything about the registry: its credentials follow in
the next entry. Its TLS certificate is not a decision: the checks are the same whether a public CA
or a self-signed or private-CA certificate is used, only the outcome differs. With a public CA
nothing is distributed; with a self-signed or private-CA certificate the provider must place the CA
where each pulling client reads it, containerd on every site controller, Docker on the build host,
the OS trust store on the staging host, and, only with DPF, containerd on every managed-host DPU,
before the first pull. No setup.sh phase, DPU provisioning step, or document does this, and
preflight.sh skips its image checks on an untrusted registry instead of failing. The tool reports
the failing vantage point; it does not provide the configuration procedure. Beyond images it also
serves, when the site is air-gapped or the provider builds: the NICo DPUService charts from an OCI
or HTTPS Helm repository (`NICO_DPF_HELM_REPO_CARBIDE`, matched by
`[dpf.services.*].helm_repo_url`), the mirrored DOCA charts in an air-gapped site
(`NICO_DPF_HELM_REPO_OCI`, `_HTTPS`), and the BFB or the BF4 OS ISO with its PLDM bundles over HTTP
(`[dpf.deployments.*]` `bfb_url`, `bluefield_software`). Reach from the DPU network is the DPU
egress for image pulls entry in the DPF section. The image entries in section 2 point here instead
of repeating this

Support: 1 setup.sh flag

## registry-authentication

Unset while `global.imagePullSecrets: imagepullsecret` is still referenced is a preflight error
unless the Secret exists. Remove the reference for an anonymous registry. setup.sh supports one
credential shape, a username and a password or static token presented as a `dockerconfigjson`
secret; a registry that authenticates by client certificate, OIDC, or node-level containerd
credentials is handled outside setup.sh and takes the second option. Short-lived cloud registry
tokens (ECR, GCR, ACR) fit the first option only until they expire; refreshing them is the
provider's problem. Without an NGC key this is the registry host's credential, not NGC's; set
`REGISTRY_PULL_USERNAME`, since the default `$oauthtoken` is NGC's convention. The support was
written for NGC: the preflight pull test speaks the bearer-token flow and basic auth, but no test in
the tree and no development bring-up exercises a credentialed provider registry, so treat it as
unverified until a site has run it. The DPU side has its own secrets: `nico-pull-secret` for the
private NICo DPUService images (from `NICO_DPF_NICO_NGC_API_KEY`), `NICO_DPF_IMAGE_PULL_SECRET` for
a private DPF operator mirror, and `imagePullSecrets` in the DPFOperatorConfig template
(`operators/dpf/dpfoperatorconfig.yaml.tmpl`, a commented-out alternative) for operands in a private
registry

Support: 1 setup.sh flag

## dpu-in-the-site-controllers

Flashed before Kubernetes exists, via the CP-DPU ISO. Changes the IP plan (/31 per node), VIP
advertisement, and the :50100 route-target exporter. It also fixes the uplink topology, which is not
a separate decision: a DPU in DPU mode is dual-homed through the DPU with BGP unnumbered (the
network prerequisites page's Option 2, the only design the toolchain produces, since both startup
templates render `p0` and `p1` as BGP unnumbered neighbours unconditionally); no DPU, including a
BlueField left in NIC mode, which is a plain NIC to NICo, is a single uplink with VLAN separation
(Option 1). The page's "if present" also permits a dual-homed NIC without a DPU, but no NICo tooling
configures it, so it is not offered. The DPU generation is not a separate decision either: the
control-plane-dpu toolchain and the hardware prerequisites name BlueField-3 only and the scripts
contain no BlueField-4 handling, so a BF4 in a site controller is not a supported configuration; BF3
ports run at 200 Gb, so optics and cabling must match; the tested DOCA and HBN versions are the HCL
pins. The MetalLB advertisement mode follows too: with a DPU the VIPs can only be routed over BGP,
since the controllers sit on /31 links to their DPUs; without a DPU the reference is still BGP
straight to the ToRs, and `L2Advertisement` is the dev and test mode that `values/metallb-
config.yaml` and the quick-start label as such. The mode is read from the file, not asked

Support: 4 None

## smn

README calls `fnn` optional; the build script treats `--no-fnn` as test-only. The term SMN is never
defined in the docs. With SMN the managed hosts' out-of-band prefixes (host BMCs, DPU BMCs, DPU OOB
ports) sit in a datacenter-owned EVPN VRF exporting route target 900, and the site controllers reach
them only through the control-plane DPU's VRF, which imports 900 and exports the controllers' routes
with 50100; the admin network stays outside the SMN. The SMN is the datacenter's construct and does
not require DPUs: without them the ToR takes over the DPU's role (`control-plane-network.md` 1.3.2)
and the site controllers have no DPU site file. Without the `fnn` block on a DPU site the DPU
renders no EVPN configuration and the OOB prefixes must be reachable by plain routing; that is the
test-only path. Release 1 of the tool validates the two SMN options; no SMN is reported as not
validated, like the air-gapped modes

Support: 4 None

## managed-host-boot-paths

Tick every kind the site will ingest. The two site-wide answers follow from the ticks and are filled
in by rule: the Managed-host DPU policy is `manage` when any DPU kind is present, else `ignore`, or
`nic` when NICo flips the DPUs; Hosts booting from an onboard NIC is None only when every host boots
through its DPU. A DPU kind next to a zero-DPU or flipped kind means the records of the latter carry
a per-host `dpu_policy` override, since a per-host `manage` cannot override a site-wide `nic` or
`ignore`. Only the first kind gives overlay VPCs: NICo builds the VRF on each host's DPU and
enforces isolation, security groups, peering, and routing profiles there. The other three kinds
attach instances to HostInband underlay segments and can only belong to Flat VPCs, where NICo
allocates addresses and keeps the bookkeeping and the provider's fabric enforces isolation. Changing
a host's kind after ingestion means force-delete and re-ingest. Whether DPU hosts use DPF is the DPF
entry. The host BMC network is not a separate decision: dedicated OOB is the default for every kind,
and only a zero-DPU host or a host NICo flips to NIC mode may instead put its BMC on the HostInband
segment next to the host OS NIC (`bmc-oob-setup.md`; `ip-and-network-configuration.md` §1.5). The
exception never applies to a DPU BMC or DPU OOB port. The tool reads the choice from the inputs, a
`host_bmc` interface entry allocating from HostInband on the expected-machine record, rather than
asking

Support: 2 values file for the site-wide policy and the segments; 4 None for the expected-machine
records, loaded with nico-admin-cli after the install and before ingestion

## dpf

Skip for no-DPU sites or the iPXE DPU path, where NICo installs the DPU OS itself from the NICo BFB
that `nico-pxe` serves (the vanilla DOCA BFB customised with the NICo services) and the DPU agent
needs no DPF. The quick start calls that path "still on iPXE"; the SMEs said on 2026-11-03 that two
of the three production NCPs run it, so Skip is validated in release 1, not treated as legacy. DPF
is resolved per host (`dpf_enabled` on the expected-machine record), so a site can run DPF hosts
next to iPXE hosts; this register does not ask for that mix, by decision of 2026-11-05, since no
known site runs it. A site that does lists its iPXE hosts with `dpf_enabled = false` and runs the
Skip branch's iPXE rows for them by hand. Two-phase deploy with Install: DPF off, BMC root seeded,
DPF on. keepalived `virtualRouterID` 126 must be unique on the segment

Support: 1 setup.sh flag

## managed-host-dpu-generation

Applies to the DPUs in managed hosts; the site controllers' DPUs are the next decision. SuperNIC
lockdown keys follow from this choice and are not decided separately: ASTRA (CX9 plus BF4) manages
its own keys, every other S-VPC fleet uses NICo's HKDF derivation, hardware-only or tenant-mixed,
whose site-wide root must be backed up (`supernic_lockdown_key_management.md`). BF3 is provisioned
from a BFB bundle; BF4 is provisioned from an OS ISO plus PLDM firmware bundles and needs
`bluefield_software` instead of `bfb_url`. That path exists only under DPF, so any BF4 generation
requires DPF Install; the non-DPF iPXE path installs a BFB and takes BF3 only. Vera Rubin trays
carry BF4, so a VR fleet implies DPF. The generations run side by side as separate deployments, so
tick every one the fleet contains; each is its own DPUDeployment with its own provisioning source,
flavor, service set and node label, and `deployment_name`, `flavor_name` and `node_label_key` must
differ between them. Nothing selects a deployment by hand: NICo routes a host by what it reads, a
DMI product string containing B4 or BLUEFIELD-4 means BF4, Astra if the expected machine lists a CX9
NIC, else generic; everything else is BF3, upgraded to GB200 by the nvconfig profile. A BF4 block
must not carry `bfb_url`, a BF3 block must not carry `bluefield_software`. BF4 Astra renders a
`DPUFlavorTemplate` per DPU with underlay rows taken from the expected machine's CX9 entries,
requires `deployment_scoped_service_interfaces = true`, `[ewethers_config]` with `astra_enabled =
true` and the Astra bit lengths, the operator-created `ra2.2-runtime` ConfigMap, one DPU per host,
and adds the Weave and Xplane extra services from nvstaging (reach covered by the registry entries).
Extended 2026-11-06 from the dpf.toml review. The tested DOCA and HBN versions are the pins listed
in the HCL, not the latest releases, and are not repeated here because they move per release. The
HCL still lists BlueField 2; it is not a target for new sites

Support: 2 values file

## custom-default-storageclass

setup.sh installs local-path-provisioner unconditionally, with no skip flag, so the only question
with different checks is who provides the default class. Which class each component uses is an
input, not a decision: the row is the same for every class, so the names live in the unconditional
"Storage classes" block. SAN, NAS, or Ceph are not required. With DPF installed, Kamaji's etcd is
pinned to `local-path` in the shipped operator values, so that class must exist in either case;
preflight warns about it when the default marking is off

Support: 1 setup.sh flag

## custom-storage-classes-for-components

An intent check, not a new input: the class names are read from the environment and the values
either way, and the per-class rows live in the unconditional "Storage classes" block. The question
exists so that a provider who meant to redirect a component and forgot the value, or redirected one
without meaning to, is told before install. Only Vault and Postgres have a supported override; the
knobs are documented in the helm-prereqs README tables only, not under `docs/`

Support: 1 setup.sh flag for Vault; 2 values file for Postgres

## evpn-overlay-peering

Both options are current. NICo does not deploy or manage route servers; with `enable_route_servers =
true` and `route_servers = [...]` in the site TOML, the DPU agent configures a `routeserver` BGP
peer-group on each DPU with multi-hop TTL 255, external AS, and the L2VPN-EVPN address family only,
IPv4 unicast disabled. The config keys are in `crates/api-core/src/cfg/file.rs`, the admin CLI has a
`route-server` command group, and the health probe `BgpPeeringRouteServer` with its playbooks covers
the failure case. Option 1 needs the ToRs, and ideally every tier, to accept EVPN sessions from the
DPUs; Option 2 needs at least two route servers reachable from the DPU loopbacks, which can run on
the site controllers. Listing their addresses is not enough: the provider deploys the route servers,
gives the set its own ASN, makes them reachable multi-hop from the DPU loopbacks, and configures
them to accept EVPN-only sessions from every DPU ASN in the pool; `route_servers` is a list of plain
IP addresses and can be changed at run time with `nico-admin-cli route-server add`. The ToRs need
the underlay eBGP unnumbered in both options; Option 2 only lifts the EVPN requirement from the ToRs
and spines. The docs recommend neither option

Support: 2 values file

## recursive-resolver-for-managed-machines

Managed machines, host OS, DPU OS, and both BMCs, never query `nico-dns`; they query this resolver,
which must answer the `.forge` service zone, the site zone, and external names. The `.forge` names
(`carbide-api.forge`, `carbide-pxe.forge`, `carbide-static-pxe.forge`, `carbide-ntp.forge`,
`unbound.forge`, `otel-receiver.forge`, `socks.forge`) are hard-coded in the DPU agent and boot
images, so without one of the two options DPU bring-up hangs on PXE, NTP, and API lookups while
every chart shows healthy. The nico-core chart default is off and the helm-prereqs values ship it
on. Option A needs upstream forwarders set and public recursion allowed unless the site is air-
gapped; the TLS SANs for the `.forge` names must be added to `certificate.extraDnsNames` in either
case

Support: 2 values file

## custom-pxe-and-http-boot-url

Intent checks. DHCP option 67 is always on: `nico-dhcp` answers a UEFI HTTP-boot client with
`http://<PXE VIP>:8080/public/blobs/internal/<arch>/ipxe.efi`, built from the `provisioningServer`
Kea value. The two boxes are independent add-ons: the override only changes the URL option 67
carries; the vendor pin writes the same URL into the BMC so firmware that ignores option 67 still
boots from it, and the list is empty by default. Neither ticked is the default. May coexist with a
site PXE server. `nico-static-pxe` hostname is hard-coded and needs a VIP The former Tenant boot
path entry folded here 2026-11-06: its external boot server is the Custom PXE URL box, tenants can
already supply their own iPXE script and cloud-init per instance within the default path, and a per-
VPC tenant-owned boot server exists only as a proposal (proposal held outside this repository), so
it is not an option.

Support: 2 values file

## credential-store

Vault is the historical and shipped default: setup.sh installs it unless `--skip-vault` (or
`NICO_SKIP_VAULT=true`) is given, which needs the Postgres store and cert-manager issuance. Postgres
is the direction of the Vault-elimination design, not the default. Reads walk `backends` in order and the first
answer wins, each backend named once; writes go to `writer` only. The Postgres store is an append-
only journal whose entries are envelope-encrypted with a DEK wrapped by a KEK, so the KEK must be
backed up apart from the database: a dump without every KEK its rows reference is unreadable. Vault
stays required for PKI unless the cert-manager flags in `[certificates]` are set, and the Vault
client is still built while `import_from` is set, even after the import completed; the Vault token
Secret the nico-api template names must exist in both branches. A single-replica rolling update
starts the new pod before the old one stops, so the old pod can keep writing during its grace
period. Reviewed 2026-11-06 Background: The credential store holds every credential NICo manages:
BMC logins, switch and UFM accounts, DPU factory defaults, the site-wide BMC root and its rotation
versions. Two implementations exist. **Vault KV** is a key-value secrets engine in the Vault that
setup.sh installs on the site controllers in phase 3; nico-api reads and writes it through the Vault
client configured by `VAULT_ADDR`, `VAULT_KV_MOUNT_LOCATION` and the token Secret, and the same
client serves PKI unless cert-manager issuance is on. **Postgres envelope-encrypted** keeps the
credentials in the Core database instead: each entry is encrypted with a per-entry data key (DEK),
and the DEK is wrapped by a key-encryption key (KEK) held by a KMS provider, so the database alone
never exposes a credential; the store is an append-only journal where the newest entry for a path is
the credential and an empty password means none. The `[secrets]` section wires them together:
`backends` is the read chain (first backend with an answer wins), `writer` is where new writes go,
and `import_from = "vault"` copies the Vault contents into Postgres once at startup, `missing_only`
or `all`, for a site that migrates. A new site can start on Postgres directly; an existing site
migrates by reading Postgres first with Vault as fallback, importing, then dropping Vault from the
chain. Where the KEK lives is the next entry, Key wrapping for the Postgres store.

**Vault KV**, the shipped default, needs no `[secrets]` section at all; writing it explicitly is:

```toml
[secrets]
backends = ["vault"]
writer = "vault"
```

**Postgres**, new site, Postgres only (a provider block from the next entry is required):

```toml
[secrets]
backends = ["postgres"]
writer = "postgres"
```

**Postgres**, migrated site, one-shot import then Vault as fallback until it is dropped from the
chain:

```toml
[secrets]
backends = ["postgres", "vault"]
writer = "postgres"
import_from = "vault"
import_approach = "missing_only"   # or "all"
```

Support: 2 values file; setup.sh has no knob for the store itself, only `NICO_KMIP_CLIENT_DIR` for
the KMIP provider

## key-wrapping-for-the-postgres-store

Multi-select because providers coexist by design: `active` wraps new writes while every other
configured provider still unwraps the `kek_id`s it holds, so a site mid-rotation or mid-migration
has two. No default is starred: `active` and `providers` are required, there is no shipped provider,
and the Postgres store fails the boot without one. The inline `{ value = ... }` key source is a
development form of Integrated, not a type, and is flagged. Transit needs manual Vault engine and
policy setup that setup.sh does not do. KMIP is merged but no server is qualified yet (dsx-ai-
factory/infra-controller#3253). Reviewed 2026-11-06

Support: 2 values file; 1 setup.sh flag for the KMIP client Secret

## certificate-issuance-overrides

Who signs the run-time machine and UFM certificates. Nothing ticked is the default: nico-api calls
Vault PKI directly through `VAULT_PKI_MOUNT_LOCATION` and `VAULT_PKI_ROLE_NAME`. The two flags are
independent, so a site can move machine certificates first and UFM later. Service transport
certificates (nico-api TLS, Vault, OTLP) are cert-manager `Certificate` resources from `site-issuer`
or `vault-nico-issuer` created by helm-prereqs and are not part of this choice; all issuers end at
the same `site-root` CA, which the Root CA entry decides. With a box ticked, nico-api generates a
P-256 key in memory, submits a CSR-only `CertificateRequest` to `issuer_kind/issuer_name` (default
`ClusterIssuer/site-issuer`) in its own namespace, validates the result against `[tls]
root_cafile_path`, cleans up, and builds no issuance Vault client; the key never enters etcd. An
external cert-manager issuer is the same path with `issuer_name` pointing at an issuer that chains
to the trusted root, a value, not a third option. The vending backend for whatever stays on Vault is
a value too: `backend = "shared_vault"` (default, the credential store's client) or
`dedicated_vault` with its own address, mount and role, ignored once both boxes are ticked; folded
from the former Certificate vending backend entry 2026-11-06

Support: 2 values file

## root-ca

This is the CA NICo issues from: `site-issuer` and `vault-nico-issuer` are two paths to it, and
every service, machine and UFM certificate chains to it. Supplying a CA hands its private key to
etcd and to Vault. The admin client CA is a different trust direction and its own decision, Admin
client CA, split out 2026-11-06. Changing the root after install is a CA rollover outside this
register

Support: 2 values file for the switch; 4 None for creating the Secret, which no README procedure
describes

## custom-admin-client-ca

Who may talk to the admin API, not who signs NICo's certificates. NICo never contacts the
organisation PKI: the bundle only lets nico-api verify the client certificates admin users present,
which they obtain from their PKI themselves with the CN, O and OU the authorization rules expect.
The bundle is combined with `root_cafile_path` into one client trust store, so a dedicated admin-
client issuing intermediate whose whole population is meant to have admin access is the recommended
shape, with a globally unique PrintableString CN. TLS trust alone grants nothing: Casbin and the
internal RBAC still gate every call. Recommended for production in the docs. Split from Root CA
2026-11-06 The default issuance path for admin CLI certificates is the Vault PKI role `nico-cli-
client` that the vault-config job creates when `vault.nicoCliClientRole.enabled` is true (EC P-256,
1 h TTL, 12 h max), paired with `nico-api.auth.additionalIssuerCns: ["site-root"]` in the helm-
prereqs Core values; it is the issuer CN, not the OU, that authorises the certificate. Folded from
the former Admin and CLI auth entry 2026-11-06.

Support: 2 values file

## autonomous-bmc-and-uefi-credential-rotation

Both false by default and not exposed by setup.sh. They are site-wide switches for passive rotation:
with a switch off, a Ready host never enters `RotatingBmc` or `RotatingHostUefi` by itself even when
it lags the staged target; the operator's force-converge triggers bypass the switch. Rotation is
staged with `credential rotate`, which auto-generates a password when none is given. Version 0 of
the site-wide BMC root is bootstrap input and must not be changed after ingestion; rotate to v1 and
later, which live in the persistent backend. Do not stage BMC rotation on a DPF site: the pinned DPF
v26.4.0 uses one shared `bmc-shared-password` Secret and cannot authenticate a split fleet (dsx-ai-
factory/infra-controller#6147). Keep both off during an upgrade or the Vault-to-Postgres migration
until the whole fleet runs one configuration. Reviewed 2026-11-06

Support: 2 values file

## dpu-bootstrap-ca-ipxe-provisioned

DPU provisioning on the iPXE path only, never host Scout boots; DPF sites use the next entry.
`embedded` and `mounted` fail closed with no download fallback. Changing the mode needs NICo
upgraded and artifacts published first, then the DPUs reprovisioned; root rotation uses an overlap
bundle. The network checklist in `ip-and-network-configuration.md` asks to select the mode
intentionally. Reviewed 2026-11-06

Support: 2 values file; 4 None for `embedded`, which needs a custom BFB from `cargo make --cwd pxe
build-boot-artifacts-bfb`

## dpu-agent-bootstrap-ca-dpf-provisioned

Only with DPF Install. The URL override only changes where the bundle is fetched; HTTPS
authenticates it only if the agent image already trusts that chain. `mounted` validates and installs
the projected bundle, fails closed when it is absent or invalid, never falls back, and requires the
chart's `certsDir` to stay at `/opt/forge`. A Secret labelled `dpu.nvidia.com/image-pull-secret=""`
in `dpf-operator-system` is propagated into the DPU cluster by DPF; a ConfigMap is not and must be
created there by hand. Rotate by creating a new versioned object, changing `name`, restarting
carbide-api, and verifying each agent installed the overlap bundle before rotating the API chain.
Reviewed 2026-11-06

Support: 2 values file

## dpu-os-login-password-dpf

Intent check, agreed 2026-11-06. Only with DPF Install; the legacy iPXE `bf.cfg` sets no password
either. The strings are appended verbatim to every deployment's DPUFlavor `bfcfgParameters` and
sourced as shell by the BFB installer, so the hash must be single-quoted or its `$` sections expand;
`{{` is rejected at startup because Astra renders a Go template. Any change reprovisions every DPU
of the affected deployments, and `bf.cfg` is applied at install, so a reprovision is also the only
way a new password reaches installed DPUs. The hash is stored in plain text in the DPUFlavor CR,
readable by anything that can read `dpuflavors` in `dpf-operator-system`, and is offline-crackable;
treat it as site-sensitive. Not exposed by setup.sh; the provider edits the TOML inside the Core
values

Support: 2 values file

## machine-identity-spiffe-jwt-svid

The code default is disabled, but the nico-api chart's base TOML turns it on with
`current_encryption_key_id = "kv1"`, so Enabled is what a default install runs. Nothing in helm or
helm-prereqs seeds `machine_identity.encryption_keys.kv1`; the day-0 guide says an enabled site with
a missing key id crash-loops nico-api, so the key is a day-0 task and a candidate issue. Enabled but
invalid fails startup; there is no hot reload. Disabled is a tenant-facing feature loss, not an
operational simplification. Reviewed 2026-11-06

Support: 2 values file

## rest-api-auth

Exactly one of Keycloak or issuers must be set; the chart template fails on neither or both. The
bundled Keycloak is `start-dev --import-realm` over plain HTTP with clients `nico-rest` and `ncx-
service` and a fixed client secret: a development IdP, and the quick-start recommends the provider's
own Keycloak or OIDC provider for production. Two documentation mismatches: the quick-start says the
Keycloak deployment is still created when disabled, but setup.sh skips phase 7d; and the quick-
start's issuer example uses `issuer` plus `audience` while the chart README uses `name`, `origin`,
`jwks`, `issuer`; candidate doc issues. Reviewed 2026-11-06

Support: 2 values file; setup.sh phase 7d runs the Keycloak installer only when `keycloak.enabled`
is true

## optional-components

Tick what the site deploys beyond Core and DPF. setup.sh has no DPS toggle and no Flow toggle of its
own: Flow and the site-agent go with REST, and `--skip-core` is a rerun mode, not a site decision. A
clear REST box means the central multi-site REST the overview describes, which no page says how to
deploy; setup.sh offers only `--skip-rest`, which drops the agent too, so the tool reports that
choice as unsupported. RMS is required when the site has GB200 or GB300 NVL72 racks; in-cluster
versus external is the RMS entry. The observability box is the full local stack; the provider's own
stack is the Observability entry with the box clear. InfiniBand: UFM is external; the config struct
accepts exactly one endpoint and only the fabric id `default`; pkeys run 0x0 to 0x7FFF and must not
collide with partitions already defined in UFM; HA mode and the UFM-side security settings from
`ib_runbook.md` are set with shell commands on the UFM host, which a read-only tool on the staging
host cannot see. NVLink partitioning is the tenant-facing feature, logical partitions that let
instances share GPU memory across trays, distinct from RMS managing the NVLink switches as hardware,
which comes with the rack profile; GB200 compute nodes only, a GB300 site leaves it clear; NMX-C is
external, NMX-M unsupported. Tracing: spans leave nico-api only when `[tracing] enabled = true` is
set or toggled at run time with `nico-admin-cli set tracing-enabled true`; the book still calls
traces roadmap. Release 1 validates the default ticks, REST and RMS; the other boxes run their rows
only when a provider ticks them, and the SME meeting covered neither InfiniBand nor NVLink
partitioning

Support: 1 setup.sh flag for the REST group, RMS, the observability stack, Contour and the overlay;
2 values file for InfiniBand, NVLink partitioning and tracing

## rms

RMS is required when the site has GB200 or GB300 NVL72 racks, whose trays, NVLink switches, and
power shelves it manages; a site without rack-scale systems leaves the rack-manager box clear in
Optional components. Skipping does not remove the RMS DB prereqs; also set `rms.enabled=false` in
the helm-prereqs values. External RMS is documented in one sentence on the component-manager page,
"point `[rms] api_url` at it and pass `--skip-rms`", plus the chart value comments. The part no page
covers is the mTLS material: in-cluster, the RMS client reuses nico-api's own SPIFFE certificate
because both are minted by `vault-nico-issuer`; an external RMS has a different CA, so the provider
must mount a client certificate, key, and the RMS CA into nico-api and set the three path values,
and the page does not say how The component manager is not a separate decision (folded 2026-11-06):
the nico-api chart enables it with all three backends on `rms` and dispatch through the state
controller, and a site without RMS must set both `componentManager.enabled: false` and `rms.enabled:
false` or Core initialises against an unreachable endpoint; the `nsm` and `psm` backends need
external services the charts do not install, and `mock` is for tests.

Support: 1 setup.sh flag for in-cluster and none; 2 values file for external

## rms-chart-source

The submodule pin is the supply-chain boundary: setup.sh runs `git submodule update --init
--checkout` against the recorded commit and never clones another ref; a submodule with local
modifications aborts the run. The README names the override for air-gapped sites, but a carried-in
checkout with the submodule populated needs no override, so the air-gapped mode does not imply it.
Moot with `--skip-rms`

Support: 1 setup.sh flag

## core-postgres

One database cluster serves everything, so the former REST database entry folds in here
(2026-11-06): `rest.enabled: false` only makes sense with an external Postgres and then requires
`nico-rest-pg-creds` in `nico-rest` and the Flow credentials Secret in `flow` to be pre-created,
because setup.sh phase 7 waits for them and exits otherwise. Core gets its URL from `DB_HOST`,
`DB_PORT`, `DB_NAME` in the database ConfigMap and the credentials Secret; there is no
`database_url` value. External Postgres needs `btree_gin` and `pg_trgm`, TLS, and the Temporal and
Keycloak databases and Secrets created by hand; moving data from the in-cluster StatefulSet to an
external server is not supported. preflight.sh requires three schedulable nodes unconditionally, for
Vault as much as Postgres. Memory limits scale with the host count: 4Gi to 500 hosts, 8Gi to 1,500,
16Gi to 5,000, 32Gi beyond. Reviewed 2026-11-06

Support: 1 setup.sh flag for Zalando; 2 values file for the other two; 4 None for provisioning an
external Postgres

## rack-profiles

Asked only when RMS is installed, since RMS is chosen because the site has rack-scale systems; the
question is then whether configuration work is needed. A rack profile describes one type of rack:
product family, hardware topology, how many compute trays, NVLink switches, and power shelves from
which vendors, and optionally a firmware source-of-truth URL that drives automatic rack firmware and
switch NVOS updates. Expected racks reference a profile by name and the component manager uses it
through RMS. If every rack matches a built-in, nothing is written. Otherwise the site profile is
added to the TOML before the racks are expected. List the profile names in use in the comment.
Capability counts must match the inventory, since mismatches surface as discovery errors Built-in
list corrected 2026-11-06 from `helm/charts/nico-api/files/carbide-api-config.toml`: the built-ins
set the switch role to NVIDIA count 9 and leave compute and power-shelf counts at 0 with LiteOn
shelves, and none ships a `firmware_object`; `product_family` and a vendor are required for every
role whose backend is `rms`, `count` for all three, and an empty `[rack_profiles]` is rejected at
startup when any backend is `rms`.

Support: 2 values file

## observability

Whether the local stack is installed is the observability box in Optional components; this entry
picks the pipeline shape. One decision covers metrics, logs, and traces, because the flag installs
them together. - **No pipeline** is the default. Pods write logfmt to stdout and expose `/metrics`
on ClusterIP Services, but nothing scrapes or collects. `kubectl logs` is the only access. - **Full
local stack** is `--with-observability`. It installs kube-prometheus-stack (Prometheus Operator,
Prometheus, Grafana, Alertmanager disabled), Loki, and an OTel collector DaemonSet, always together;
Tempo is the only optional piece (`WITH_TEMPO`), and the DPU OTLP gateway is a sub-option
(`WITH_DPU` with `OTEL_RECEIVER_VIP`). There is no way to install only the operator, or only Loki.
The install is non-fatal on failure. Two signals stay off even with the full stack: traces, because
nico-api exports spans only when `[tracing] enabled = true` is set in the site TOML or toggled at
run time with `nico-admin-cli set tracing-enabled true` (Tempo is installed and waiting, and the
collector already forwards to it); and alerts, because neither setup.sh nor the installer applies
the shipped rule file and Alertmanager is installed disabled. Both are values edits on top of the
flag. Forwarding from this stack to a central Grafana, Mimir, or Thanos is remote write from its
Prometheus; the values set the `forge_site` external label but ship no remote-write block. -
**External stack** means the provider operates the backends and NICo is configured to emit. The
signals are independent here and may be mixed with the local stack: - Metrics need a Prometheus
Operator or VictoriaMetrics Operator inside the NICo cluster, installed by the provider before
setup.sh, because the charts offer only ServiceMonitors on ClusterIP Services. Turn on
`serviceMonitor.enabled` in the Core values. An external Prometheus cannot scrape NICo directly. -
Pod logs need no NICo configuration when the provider's own collector reads container stdout.
Alternatively run NICo's collector and point its Loki endpoint, a values entry with no flag, at the
provider's Loki. - DPU logs ship OTLP over mTLS to a fixed name on the site network, so the
provider must run NICo's gateway with its exporter pointed at their Loki, or stand up their own OTLP
receiver under that name with a certificate from the site CA. - Traces: enable `[tracing]` in the
site TOML and point `otlp_endpoint`, or the `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` environment
variable, at any OTLP backend. The environment variable sets only the endpoint; enabling still comes
from the TOML or the runtime toggle. - Dashboards: the umbrella values can package the NICo
dashboards into a ConfigMap for a Grafana sidecar; `nico-core-health.json` is also under `helm-
prereqs/observability/dashboards/`. - Alerts and notifications: see "Alerting hooks". NICo ships
rules, not notification code; paging, chat, and webhooks are receivers in the provider's
Alertmanager. preflight.sh, in the release this tool is built from, checks none of the external-stack
prerequisites. With
ServiceMonitors enabled and no operator CRDs, the Core install fails on an unknown kind after five
phases have run.

Support: 1 setup.sh flag for no pipeline and for the full local stack (metrics and logs); 2 values
file for traces and alerts in any shape, and for the external stack

## measured-boot-attestation

The code default is false, the chart's base TOML sets true, and helm-prereqs sets it back to false,
so Off is what setup.sh installs and is starred (resolved 2026-11-06; the earlier note about
disagreeing docs stands as history). Hosts only, DPUs are not attested. On adds a `Measuring` state
before `Ready`: without a loaded EK CA the machine fails with `MeasurementsCAValidationFailed`,
without an approval rule it waits in `WaitingForMeasurements` or `PendingBundle`, and a host that
never passes never gets Scout certificates. Quick-start Step 7 runs only the site-wide `trusted-
machine approve \* persist --pcr-registers="0,3,5,6"`, which the docs call permissive and caution
against because no PCR values are enforced. The human verification of the EK CA source is why
loading is manual

Support: 2 values file; the CA load and the approvals are runtime CLI actions

## spdm-and-nras

Off by default and, per the design doc, no deployment has turned it on. On reads the BMC's Redfish
`ComponentIntegrity` resources, selects the SPDM 1.1 attesters (`HGX_IRoT_GPU_*`, `ERoT_BMC_0`,
`VERA_CPU_0`), and sends evidence to NRAS, an external NVIDIA service reached over HTTPS from nico-
api, so it cannot work on an air-gapped site. Startup fails when `enabled` is true without
`nras_config`; all four fields are required when the table is present. Nothing is attested until an
SPDM profile exists; seeding profile `any` is the documented start. Reviewed 2026-11-06

Support: 2 values file

## firmware-automation

The chart's base TOML sets `autoupdate = true`; helm-prereqs sets it false with `no_reset_retries =
true`, so Off is what setup.sh installs. Per-machine policy overrides the global switch (`nico-
admin-cli machine auto-update --enable|--disable|--clear`); the legacy `host_enable_autoupdate`
lists are unreliable. Models with `explicit_start_needed` wait for a window opened with `managed-
host start-updates`, 24 hours by default. `requires_manual_upgrade` parks MNNVL-capable hosts in
`WaitingForManualUpgrade` until `host reprovision mark-manual-upgrade-complete`. The cap is the
lesser of `_absolute` (20 shipped) and `_percent`, computed on healthy hosts; zero or negative
disables automatic updates, and the percent form is noted as buggy. `autoupdate` also gates pre-
ingestion upgrades. The catalog itself is not a decision but merged values, folded here 2026-11-06
from the former Host firmware catalog source entry: static `host_models` first, then `metadata.toml`
directories under `firmware_directory`, then the Host Firmware Config REST API with the highest
precedence; an invalid `host_models` entry fails config load, an invalid `metadata.toml` is skipped
with a log line, and `nico-admin-cli firmware show` prints the effective result

Support: 2 values file

## provider-internal-tenant

Profile names are free-form in Core, but the REST API accepts only `external`, `internal`, and
`privileged-internal` for VPC creation, so a provider tenant that creates VPCs through REST must use
one of those. A lower access tier grants broader reach: a VPC cannot request a profile with a lower
tier than its tenant's. Change a tenant's profile only while it has no active VPCs. New tenants get
`EXTERNAL` unless the default is changed None is not supported. Boot and cloud-init depend on nico-
pxe, so a tenant VPC without the import cannot provision. Cutting tenants off from the control plane
is an open feature request with no issue filed yet; the analysis is held outside this repository

Support: 2 values file for the profiles; the tenant assignment is a runtime CLI action

## break-fix-and-repair-workflow

NICo has built-in support for the hand-off, not for the repair itself. A tenant releases an instance
with a `machineHealthIssue`; NICo marks the machine `tenant-reported-issue` and, with auto-repair
on, `repair-request`, which keeps it out of the normal pool. A repair tenant, granted targeted
instance creation by a Provider Admin, claims the machine, sets `repair_status` to `InProgress` and
then `Completed` or `Failed`, and releases with `isRepairTenant: true`. `Completed` returns the
machine to the pool; anything else keeps it quarantined. With auto-repair off the machine stays
blocked until a provider operator clears the issue or requests repair by hand. Provider templates
`RequestRepair` and `OutForRepair` cover manual escalation. Online repair without release is a
separate tenant runbook. Physical break-fix, RMA, and the repair tenant's tooling are the provider's

Support: 2 values file for the plugin and the profile; the repair tenant, its targeted-instance
grant, and the overrides are runtime actions

## vpc-isolation-behavior

Open is for a single-tenant or lab site; a provider with more than one tenant keeps mutual
isolation, which is what the deny-prefix and null-route rules assume. Added 2026-11-23 from the
v2.0.10 key catalogue.

Support: 2 values file

## vpc-peering-policy

The creation-time key is the decision; `_on_existing` says whether peerings made under an earlier
policy stay active after a change. Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## default-tenant-routing-profile

Whatever the value, it must be a profile the TOML defines; Core's default `EXTERNAL` is only safe
when such a profile exists, which the config check verifies. Added 2026-11-23 from the v2.0.10 key
catalogue.

Support: 2 values file

## host-naming-strategy

Names are derived by Core when a machine is registered and recomputed by the chosen rule; the
strategy is a site-wide choice that operators see in every machine listing, so it is decided once.
Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## compute-allocation-enforcement

Always needs an allocation for every tenant before any instance request, so it belongs with a
provider that drives allocations from its own systems. Added 2026-11-23 from the v2.0.10 key
catalogue.

Support: 2 values file

## bmc-basic-auth-fallback

A security choice, not a convenience: with the fallback on, the BMC root credential is sent with
every request to a BMC that cannot hold a session. Turn it on only for a fleet whose BMCs lack
`SessionService`, and record which models. Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## tpm-required

The reference marks `false` as testing only. The register holds it to the Measured boot attestation
entry: attestation reads the TPM, so the two cannot be Not required and On together. Added
2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## dpu-agent-upgrade-policy

The TOML value seeds the policy at first start; the CLI changes it afterwards, so the TOML and the
running policy can differ by design. Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## admin-web-ui

The admin pages sit behind the same mTLS and authorization as the gRPC API; turning them off removes
the browser surface, nothing else. Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## api-listen-mode

Plaintext is a lab or proxy arrangement; with it the Root CA and admin-client CA entries describe
certificates nico-api never sees, so the config check warns on every run. Core reads an unknown
spelling as TLS. Added 2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file

## component-manager-backends

The backend fields default to `rms`, so a site that wants one RMS role must set the other two to
real non-RMS values, as the reference's third example shows. Startup validation in Core checks the
product family and the vendors of the `rms` roles; the config check does the same before the
install. An rms role with `rms: Not applicable` is a contradiction the gate reports. Added
2026-11-23 from the v2.0.10 key catalogue.

Support: 2 values file
