# Upgrading NICo

`setup.sh` is designed to be **idempotent** for supported deployment topologies: running it against an existing NICo installation upgrades each component in place. The same script and values files used for initial installation are the mechanism for upgrades — there is no separate upgrade script. For a predecessor Flow Deployment that bundles PSM or NSM, first choose whether to preserve it or follow the [manual Flow-only overwrite guidance](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#upgrading-deployments-that-bundled-psm-and-nsm).

This page documents how each component behaves when you re-run `setup.sh` against a live cluster, what to prepare before upgrading, and version-specific considerations for supported upgrade paths.

## How setup.sh handles upgrades

After any required manual Flow overwrite, every installation phase is safe to re-run:

| Phase | Behavior on re-run |
| ----- | ------------------ |
| **1 — local-path-provisioner** | Manifests applied using `kubectl apply` are idempotent. The StorageClass is **deleted and re-created** on every run (its `provisioner` field is immutable). Existing PVs and PVCs are unaffected, but new PVC provisioning fails during that brief window. |
| **1b — postgres-operator** | `helmfile sync` issues `helm upgrade --install` — upgrades the release in place. Existing `PostgreSQL` CRs (including `nico-pg-cluster`) are untouched. |
| **1c — MetalLB** | CRDs are applied server-side with `--force-conflicts`. Any Helm-owned CRDs from a prior install have their ownership labels stripped before sync, preventing deletion. `helmfile sync` upgrades the release. Existing `IPAddressPool`, `BGPPeer`, and `BGPAdvertisement` instances are preserved and re-applied (idempotent `kubectl apply`). Refer to [MetalLB CRD ownership](#20--21-metallb-crd-ownership-migration). |
| **2 — cert-manager** | `helmfile sync` upgrades the release. Existing `ClusterIssuer`, `Certificate`, and `CertificateRequest` objects are untouched. The site CA bootstrap and, on a Vault site, the Vault TLS bootstrap certs are re-applied server-side; existing certs that are still valid are not reissued. The `site-issuer` ClusterIssuer is a hook that each `nico-prereqs` sync deletes and recreates. |
| **3 — Vault** | `helmfile sync` upgrades the release. The StatefulSet uses `updateStrategy: OnDelete`, so running Vault pods are left alone. A changed pod template, for example new probe settings, reaches a pod only when that pod is deleted, and `setup.sh` prints a warning naming such pods. Skipped on a site installed with `--skip-vault`. |
| **4 — Vault unseal** | `unseal_vault.sh` checks whether Vault is already initialized. If it is, it skips `vault operator init` and only unseals any pods that were restarted and became sealed again. The Vault cluster keys (`vault-cluster-keys` Secret) and root token (`vaultroottoken`) are preserved. With `--skip-vault`, this step is skipped and `setup.sh` creates and labels the `nico-system` namespace itself. |
| **4 (SSH host key)** | `bootstrap_ssh_host_key.sh` detects an existing SSH host key Secret and skips re-generation. The cluster's SSH identity is preserved across upgrades. |
| **5 — external-secrets + nico-prereqs** | When the `nico-prereqs` release still records `external-secrets.io/v1beta1` objects, `helmfile sync` first re-syncs `nico-prereqs` alone, which rewrites them as `v1` while ESO still serves both versions. `helmfile sync` then upgrades `external-secrets` and `nico-prereqs`. An `external-secrets` release older than 0.16.2 must be staged to 0.16.2 before the run; refer to [Upgrading from External Secrets Operator before 0.16.2](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#upgrading-from-external-secrets-operator-before-0162). Existing `ClusterSecretStore` and `ExternalSecret` objects are reconciled to their new definitions. The ESO controller re-syncs all secrets on the next poll cycle. |
| **5b — DPF** | DPF components are upgraded through their Helm charts. The `DPFOperatorConfig`, `DPUCluster`, and `DPUService` objects are preserved. Refer to [DPF version update](#20--21-dpf-version-update). Setup waits for a reported operator version that matches the target and meets the applicable image-tag version floor. If the check times out, setup stops before deploying Core. Refer to [DPF Upgrade Source](#dpf-upgrade-source). |
| **5c - [RMS](https://docs.nvidia.com/rms/documentation/home/)** | Unless `--skip-rms` is passed: the rack-manager release is upgraded using `helm upgrade --install` from the pinned `helm-prereqs/nv-rms` submodule. The RMS database on `nico-pg-cluster`, the ESO-synced credentials, and the operator-edited state are preserved. Seeding is create-if-absent; re-runs never overwrite. The RMS certificate is issued by `site-issuer` for 1 year and is renewed after about 8 months. RMS does not reload its TLS material, so after a renewal, and before the previous certificate expires, restart it with `kubectl rollout restart deployment/rms-api-server -n rack-manager`. Refer to [Upgrades That Fix the RMS Certificate Reissue Loop](#upgrades-that-fix-the-rms-certificate-reissue-loop). |
| **6 — NICo Core** | `helm upgrade --install nico` rolls out the new Core image tag. On DPF sites, the same deployment carries `[dpf].enabled = true`; there is no preliminary DPF-disabled deployment or second Core rollout. With `nico-api.siteConfig.enabled: true`, the chart hashes the site configuration inputs into the pod template, so changing `nico-api.siteConfig.nicoApiSiteConfig` also rolls `nico-api` when the image is unchanged; an unchanged rerun does not restart it. The PostgreSQL database schema is migrated by the pre-upgrade Job (uses the `imagepullsecret` Secret, which is upserted). NICo state (host records, machine state, firmware inventory) lives in PostgreSQL and is preserved. |
| **7a–7g — NICo REST** | REST components are upgraded using `helm upgrade --install`. The `nico_rest` PostgreSQL database is migrated in-place by the REST migration Job. Temporal workflow state is preserved. The Keycloak realm and client credentials are preserved. |
| **7h — NICo Flow** | The Flow-only release is upgraded in place. A predecessor Deployment or active Pod that still contains PSM or NSM is rejected before setup changes the cluster. |
| **7i — NICo REST site-agent** | The site-agent StatefulSet is upgraded. The site UUID (stored in the `site-registration` Secret) and REST site record are preserved. |

### What is preserved across upgrades

- **Vault cluster** (when installed): init state, unseal keys, PKI chain, AppRole credentials, all secrets. Vault is never re-initialized on an upgrade run.
- **PostgreSQL data**: all NICo Core and NICo REST database state, including host records, machine state, and site config in `nico-pg-cluster`. Keycloak realm data and Temporal workflow history are preserved too. They stay on `nico-pg-cluster`, or on the deprecated standalone `postgres` StatefulSet in the same namespace for a Site that still uses it. Upgrading with `auto` never moves a deployed database from one to the other. Refer to [Standalone Temporal/Keycloak PostgreSQL deprecated](#23--24-standalone-temporalkeycloak-postgresql-deprecated).
- **MetalLB site config**: `IPAddressPool`, `BGPPeer`, `BGPAdvertisement`, and `L2Advertisement` instances. These are re-applied on every run so any manual changes outside `setup.sh` are reconciled back to the values in `values/metallb-config.yaml`.
- **SSH host key**: the cluster SSH identity is preserved so BMC consoles do not require known-host updates.
- **Site UUID**: the REST site identity and site-agent registration are preserved — as long as `NICO_SITE_UUID` is unset or identical to the initial install; a different value deletes and re-creates the `site-registration` Secret.
- **Certificates**: all cert-manager-managed certificates remain valid until their natural expiry; they are not reissued on upgrade unless the new release changes a Certificate spec.

### What changes during an upgrade

- All Helm release images are updated to the new tags set in `NICO_CORE_IMAGE_TAG`, `NICO_REST_IMAGE_TAG`, and so on.
- CRD schemas are updated to their new versions through server-side apply. To check the Kamaji CRDs of an upgraded site, refer to [Kamaji CRDs After an Upgrade](#kamaji-crds-after-an-upgrade).
- ConfigMaps and Secrets produced by Helm are updated to reflect new chart values.
- The NICo Core and REST database schemas are migrated forward by their respective pre-upgrade Jobs.
- The DPF operator chart is reinstalled from the `helm-prereqs/doca-platform` commit the new `setup.sh` pins, with the operator image tag from `NICO_DPF_IMAGE_TAG` (default: the version in `helm-prereqs/dpf-versions.toml`). The DPUServices (`dts`, `doca_hbn`, and NICo's `dpu_agent`, `dhcp_server`, `fmds`, `otel`) are versioned independently by `[dpf.services.*]` in the NICo site config ([dpf.md §3.5](dpf.md#35-enable-dpf-in-the-nico-site-config)); the pin does not change them.

## Pre-upgrade checklist

Complete every item before running `setup.sh`. Missing any of these can cause the upgrade to fail or leave the cluster in a partially upgraded state.

If you are upgrading to
[asynchronous VPC peering deletion](#upgrades-that-introduce-asynchronous-peering-deletion)
for the first time, plan an API maintenance window. You must stop the old API
before starting the new one; the default rolling update does not do this.

If `flow/flow` or an active Flow Pod still contains a `psm` or `nsm` container, do not run setup yet. Preserve that release, or follow the [manual Flow-only overwrite guidance](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#upgrading-deployments-that-bundled-psm-and-nsm). Setup rejects that predecessor topology or an incomplete Flow-only rollout before making any cluster change.

<Steps toc={true}>

### Back up Vault unseal keys

Skip this step only when no `vault` release is installed, as on a site installed with `--skip-vault`. A site that still runs Vault after moving off it keeps backing the keys up until the release is removed.

Vault unseal keys are stored in the `vault-cluster-keys` Secret in the `vault` namespace. If this Secret is lost and all Vault pods restart simultaneously, the Vault data is unrecoverable — a Raft snapshot does **not** substitute for the unseal keys, because snapshots are encrypted with the same keyring the keys protect.

```bash
# Verify the backup Secret exists
kubectl get secret vault-cluster-keys -n vault -o jsonpath='{.metadata.name}'
```

Export and store it offline:

```bash
umask 077   # keep the backup readable only by you
kubectl get secret vault-cluster-keys -n vault -o json > vault-cluster-keys-backup.json
```

<Warning>
This file contains the plaintext Vault unseal keys **and the Vault root token**. Anyone holding it has full control of Vault. Store it in a secure, offline location and delete the local copy after storing.
</Warning>

### Back up the secrets KEK

If the site keeps credentials in Postgres (as detailed in [Secrets Storage](../configuration/secrets-storage.md)), the database dump below holds only ciphertext, and every key encryption key (KEK) its rows reference is needed to read it back.

With an Integrated provider, export every Secret that holds key material your `[secrets.kms]` providers reference, including keys that are no longer routed but are still needed for older rows or older dumps, and store them with the Vault unseal keys, or in the same kind of offline location on a site without Vault. Copy a key supplied from a file or an inline value from its source instead.

With a KMIP provider, the KEK lives only in the KMIP server. Back it up through that product's key backup procedure, and keep every key that retained dumps still reference until those dumps age out.

The following command exports one Secret; repeat it for each:

```bash
tmp=$(mktemp nico-secrets-kek-backup.XXXXXX)   # created with mode 0600
kubectl get secret nico-secrets-kek -n nico-system -o json > "$tmp" \
  && mv "$tmp" nico-secrets-kek-backup.json   # keep the old backup if the export fails
```

With a Transit provider the KEK lives in the Transit engine's storage, which the unseal-key export above does not include; take a Vault storage snapshot as well, for example `vault operator raft snapshot save vault-storage.snap`.

<Warning>
This file contains the plaintext KEK. Anyone holding it together with a database dump can decrypt every stored credential. Store it where you store the unseal keys and delete the local copy.
</Warning>

### Back up the databases

Take the backup **before** the upgrade. Once the new version's migrations run, the prior image tags alone are no longer a working rollback. Dump every PostgreSQL instance in the `postgres` namespace. There are **two** on a Site that still runs the deprecated standalone `postgres` StatefulSet:

```bash
umask 077
# nico-pg-cluster: nico_system_nico, nico_rest, flow, any retained predecessor psm/nsm databases,
# and temporal, temporal_visibility, keycloak when they use nico-pg-cluster
kubectl exec -n postgres \
    "$(kubectl get pods -n postgres -l application=spilo,spilo-role=master -o jsonpath='{.items[0].metadata.name}')" \
    -- su postgres -c "pg_dumpall" > nico_pg_pre_upgrade.sql

# standalone `postgres` StatefulSet (skip if the Site doesn't run it): temporal, temporal_visibility, keycloak
kubectl exec -n postgres postgres-0 -- pg_dumpall -U postgres > nico_rest_pg_pre_upgrade.sql
```

<Note>
These are **logical** dumps, not PVC snapshots. Restoring means recreating the databases from SQL — expect downtime proportional to database size — and in-flight Temporal workflows at dump time cannot be replayed. If your storage class supports volume snapshots, snapshot the PostgreSQL and Vault PVCs as well for a faster, more complete restore point.
</Note>

### Record Keycloak identity provider domains

Skip this step unless the Site runs the bundled Keycloak `24.0` and its realm has an identity provider for email login. The upgrade to Keycloak `26.8.3` removes the `kc.org.domain` entry from every identity provider. Record each entry before running `setup.sh`, as [Identity Providers](#identity-providers) describes.

### Check cluster health before upgrading

Do not upgrade a cluster that already has degraded components. Resolve any existing issues first.

```bash
kubectl get pods -n nico-system
kubectl get pods -n nico-rest
kubectl get pods -n temporal
kubectl get pods -n vault                 # while a vault release is installed
kubectl get pods -n postgres
kubectl get pods -n metallb-system
kubectl get pods -n dpf-operator-system   # if DPF is enabled — phase 5b upgrades it
```

All pods should be `Running` or `Completed`. Check for pods stuck in `CrashLoopBackOff`, `Pending`, or `Error`.

Capture the current LoadBalancer VIP assignments as a baseline — the post-upgrade verification diffs against this. The command records only stable fields (namespace, name, VIP) across **all** namespaces, so cosmetic changes such as `AGE` or port ordering cannot show up as false diffs:

```bash
kubectl get svc -A -o jsonpath='{range .items[?(@.spec.type=="LoadBalancer")]}{.metadata.namespace}{"/"}{.metadata.name}{" "}{.status.loadBalancer.ingress[0].ip}{"\n"}{end}' \
    > pre-upgrade-vips.txt
```

On a site with Vault, verify that every Vault pod is fully unsealed — a sealed Vault blocks the upgrade at phase 4. Check each pod, not only `vault-0`: after a failover, the active node can be any pod in the cluster, and `vault-0` may be a standby. Skip this check only when no `vault` release is installed:

```bash
for pod in vault-0 vault-1 vault-2; do
    echo "${pod}:"
    kubectl exec -n vault "${pod}" -c vault -- vault status -tls-skip-verify | grep -E "Sealed|Initialized|HA Mode"
done
```

Every pod should show `Initialized true` and `Sealed false`. Exactly one pod shows `HA Mode active`, and the others show `HA Mode standby`. Note which pod is active, because it is not necessarily `vault-0`.

### Pull the new release

Update your local checkout to the target release branch or tag. The commands below assume an `upstream` remote pointing at the main repository; add it once with `git remote add upstream https://github.com/dsx-ai-factory/infra-controller.git` (or substitute `origin` if you cloned the main repository directly):

```bash
git fetch upstream
git checkout upstream/release/v2.1   # or the specific release tag
```

Review the release changelog for breaking changes:

- `fern/changelog/` — user-facing changelog entries
- `helm-prereqs/` diff from the prior release — any new required values fields or removed flags

### Review values file changes

Check whether the new release added required values fields or changed any default values. If so, update your site values files to include any new required fields before running `setup.sh`.

DPF initialization now defaults to enabled. Before upgrading a site that runs without DPF, ensure the effective Core TOML explicitly disables DPF. For SRE-managed sites, the SRE team owns this configuration change, including updates to externally managed site ConfigMaps. Use this setting in the site TOML.

```toml
[dpf]
enabled = false
```

Core initializes DPF at startup independently of host inventory, so sites without DPUs also need this setting. `setup.sh --skip-dpf` can supply the opt-out in Helm-managed configuration when the supplied configuration omits `dpf.enabled`. For direct Helm upgrades or externally managed site ConfigMaps, verify that the effective Core TOML sets `dpf.enabled` to `false` before deploying.

```bash
git diff upstream/release/v2.0..upstream/release/v2.1 -- helm-prereqs/values.yaml \
    helm-prereqs/values/nico-core.yaml \
    helm-prereqs/values/nico-rest.yaml \
    helm-prereqs/values/metallb-config.yaml
```

### Update image tags

Build and push images from the same repository revision as the target release checkout, then set their tags below. The chart and setup script must come from that revision too; refer to the [image compatibility policy](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#image-configuration) for more details.

```bash
export NICO_IMAGE_REGISTRY=registry.example.com/nico   # your registry
export NICO_CORE_IMAGE_TAG=v2.1.0                      # new Core tag
export NICO_REST_IMAGE_TAG=v2.1.0                      # new REST tag
# export NICO_CORE_IMAGE_NAME=nvmetal-carbide          # only if your registry uses the legacy Core image name
```

`setup.sh` deploys NICo Core from `<registry>/nico`, the image that `make images` builds. A site whose registry holds the Core image as `nvmetal-carbide` must set `NICO_CORE_IMAGE_NAME=nvmetal-carbide`. Without it, the Core pods fail to pull their image. Preflight reports the missing image when it can query the registry with your credentials.

If you are upgrading DPF as part of this release, the DPF version is the pinned `helm-prereqs/doca-platform` commit of the `setup.sh` you run: the submodule gitlink in a git checkout, or `helm-prereqs/doca-platform.pin` in the packaged `nico-prereqs` chart, which `setup.sh` clones at that commit. There is no version variable to set, and both paths install the same commit. Air-gapped sites that set `NICO_DPF_SRC` manage that checkout themselves: update it to the same commit (`git submodule status helm-prereqs/doca-platform`, or the sha in `doca-platform.pin`), because `setup.sh` installs whatever it contains and only warns when its HEAD differs from the pin. Remove `NICO_DPF_VERSION` and `NICO_DPF_SRC_DIR` from your environment files: `setup.sh` now rejects them when installing DPF. A leftover `helm-prereqs/.dpf-src/` clone from earlier releases is no longer used and can be deleted.

DPF is enabled by default, and on DPF sites two more variables are **required** — preflight raises hard errors when they are unset:

```bash
export NICO_DPF_DPU_INTERFACE=<controller interface carrying the DPU cluster VIP>
export NICO_DPF_DPU_CLUSTER_VIP=<VIP for the DPU cluster control plane>
```

Set them to the same values used at initial install (they are not persisted by `setup.sh`).

`setup.sh` also needs a resolver for the DPU cluster CoreDNS. It reads `nico-dhcp.config.kea.hookParameters.nameservers` from the core values file in every DPF run that does not set `NICO_DPF_COREDNS_UPSTREAM`, including with `--skip-core`. Reading the file needs `python3` with PyYAML. A site that passed `--core-values` at initial install passes the same file again. Export `NICO_DPF_COREDNS_UPSTREAM` only to use other resolvers or when that file is not available. Preflight reports an error when neither gives a value.

`setup.sh` sets `spec.coreDNS.upstreamNameservers` in the `DPFOperatorConfig` to that resolver. Since DPF v26.8.0, the CoreDNS that serves the DPU cluster runs in the host cluster and forwards names outside the cluster domain, such as the `.forge` names, to the resolvers in this field. A site installed without the field gets it when `setup.sh` runs phase 5b again. Upgrades performed outside `setup.sh` must set the field. Refer to [DPFOperatorConfig](dpf.md#32-dpfoperatorconfig).

On a DPF site, check the installed DPF version and any pending target:

```bash
kubectl get dpfoperatorconfig dpfoperatorconfig -n dpf-operator-system \
  -o jsonpath='{.status.version}{"\t"}{.status.targetVersion}{"\n"}'
```

The command prints `status.version` and then `status.targetVersion`. A target that differs from the version means that the operator has not finished an upgrade. DPF v26.4.0 has no `status.targetVersion` field, so the second value is empty on that release.

`setup.sh` installs the DPF v30.0.0 operator. That operator upgrades only from v26.8.x or from another v30.0.x build. With the default operator image tag, preflight reports an error for any other installed version. Refer to [DPF Upgrade Source](#dpf-upgrade-source).

### Prepare Virtualized-to-Flat Routing for a 2.2-to-2.3 Upgrade

Before upgrading an agent that serves an active Virtualized-to-Flat peering, inspect every affected Flat prefix contained by an effective `site_fabric_null_routes` prefix. Ensure the tenant VRF learns an imported or explicitly admitted underlay route that is at least as specific as the containing blackhole, and verify forward and return reachability before starting the agent rollout. A leaked default does not qualify when the blackhole is more specific than `/0`; combining a `/0` null route with same-family default-route leakage is unsupported. Follow the [FNN-to-Flat routing prerequisite](vpc/vpc_peering_management.md#virtualized-to-flat-routing-prerequisite) for the supported route-provisioning methods.

### Run the pre-flight check

```bash
cd helm-prereqs/
bash ./preflight.sh
```

Use the same [DPF settings](../getting-started/quick-start.md#choose-whether-to-install-dpf)
for preflight and setup. If you pass `--core-values` or `--metallb-config` to
`setup.sh`, pass the same options and paths to `preflight.sh`.

Fix all errors before proceeding. On DPF sites, DPUDevice registration that
uses the shared password requires `bmc-shared-password`. In `local_first` or
`backend` mode, Core can start before the site-wide BMC root is available.
Core then retries every 60 seconds until it reads the credential and the
shared Secret exists. NICo retains an existing Secret, but does not infer
startup readiness from that retained value. Authoritative `local` mode requires
version 0 before Core starts when v0 is current or the current target cannot be
resolved.

### DPF BMC root ownership on upgrade

The backward-compatible default is
`nico-api.credentials.bmcSiteWideRootSource: local_first`. An existing
backend-owned version 0 credential therefore remains in use without a new
Secret when `NICO_DPF_BMC_ROOT_PASSWORD` is unset. When it is set, setup creates
`nico-system/nico-bmc-v0-credentials`, configures authoritative local ownership,
and deploys Core once with DPF enabled. A later DPF-enabled Core deployment
reuses that Secret even if the variable is omitted. Declining deployment leaves
it untouched. A later non-DPF Core deployment preserves the mount and local
ownership only when the installed release already uses this exact configuration;
a stray Secret is not adopted. A different supplied value fails rather than
overwriting version 0. If
coordinated BMC rotation has advanced the target to version 1 or
later, that version remains backend-resolved. A rerun also removes the obsolete
`dpf-set-bmc-root` Job and its `dpf-bmc-root-pw` and `dpf-admincli-cert` Secrets
if an interrupted older setup left them behind.

To opt into local ownership of version 0, first create a Kubernetes Secret whose
sparse credential file contains the exact existing version 0 value. Then add
both `nico-api.credentials.file.existingSecret` and
`nico-api.credentials.bmcSiteWideRootSource: local` to the persistent Core
values before rerunning `setup.sh`. As a shortcut when no other credential-file
Secret is configured, export the exact existing value as
`NICO_DPF_BMC_ROOT_PASSWORD`; setup creates and wires its dedicated Secret. Do
not use that shortcut when the Core values name another credential-file Secret.
Ensure the environment credential source does not also supply this entry,
because it precedes the file. A Secret created without the values update is not
mounted. With DPF enabled, carbide-api requires local v0 before starting on
fresh and existing sites whenever v0 is current or the current target cannot be
resolved. A target at version 1 or later does not require local v0 before
startup. This prevents a rolling update from activating local ownership while
an older replica can still register a DPU that uses the shared credential. A
transient rotation-target read failure does not block startup when local v0 is
present. If the local v0 entry is lost, restore the original value.
If the rotation target is already version 1 or later, the local
version 0 entry does not become current. If devices still use version 0, keep
the copied local value unchanged after this ownership migration; later password
changes must use coordinated BMC rotation so hardware and convergence records
advance together. On DPF sites, meet the
[shared credential rotation prerequisites](dpf.md#rotate-a-dpu-that-uses-the-shared-secret)
before staging a new target. See
[Credential Sources](../configuration/credential-sources.md#site-wide-bmc-root-version-0-ownership-policy).
NICo creates the shared Secret only when it is absent and does not change an
existing one. During a rolling update, a Core replica older than NICo 2.5
([#9649](https://github.com/dsx-ai-factory/infra-controller/pull/9649)) can
still overwrite the Secret with a newly staged target password.

<Warning>
`setup.sh -y` accepts routine prompts and preflight warnings, but stops on
preflight errors with exit code `1`. Fix the reported errors before upgrading.
The separate `--ignore-preflight-errors` option permits continuation despite
ordinary errors reported in the preflight summary and prints an explicit
continuation message. Temporal and Keycloak database safety errors still stop
setup with that override. These include a move off the standalone `postgres`
StatefulSet without a valid migration receipt, `false` on a database already on
`nico-pg-cluster`, an invalid value, a database host `setup.sh` does not manage, a
`KEYCLOAK_NS` that differs from `keycloak.namespace`, and cluster state preflight
cannot read.
Under `--skip-vault`, the Vault-free Core values errors and the legacy
PSM/NSM marker error described in
[Installing without Vault](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#installing-without-vault)
also stop setup with that override. With `--skip-dpf`, invalid Core values
rendering also stops setup before the deployment phases.
</Warning>

</Steps>

## Running the upgrade

With the checklist complete — including the [version-specific notes](#version-specific-upgrade-notes) for your upgrade path, which describe behavior that happens *during* the run — run `setup.sh` exactly as you would for a fresh install:

```bash
cd helm-prereqs/
./setup.sh -y
```

<Warning>
If a phase fails, `setup.sh` prints `SETUP FAILED` and offers: `Run clean.sh to revert the cluster now? [y/N]`. **Always answer `N` on an upgrade.** `clean.sh` is a full teardown — it deletes the Vault key Secrets (`vault-cluster-keys`, `vaultroottoken`), the `postgres`, `nico-rest`, `temporal`, and `flow` namespaces, and flips local-path PVs to `Delete` so their host directories are reclaimed. Accepting it destroys the very data the upgrade preserves. Diagnose the failed phase and re-run `setup.sh` instead.
</Warning>

`setup.sh` processes all phases in order. Phases that find their components already at the correct state complete quickly. Phases that detect a version delta or config change apply the update.

### Upgrade-specific flags

| Flag | When to use |
| ---- | ----------- |
| `--skip-core` | Skip Phase 6 only. Prerequisites and the REST stack still upgrade; NICo Core is left on its current image. Useful when the Core image did not change. |
| `--skip-rest` | Skip Phase 7 only. Prerequisites and NICo Core still upgrade; the REST stack is left untouched. |
| `--skip-rms` | Skip the Rack Management Service upgrade (Phase 5c). RMS installs **by default** (like DPF); `NICO_RMS_IMAGE_TAG` is required unless this flag is passed. Skipping leaves an existing RMS release untouched. |
| `--skip-dpf` | Skips DPF operator installation. Use on sites without DPF or sites that manage the operator and Core's DPF permissions separately. Setup preserves an explicit `dpf.enabled` value in the supplied site or base configuration. If neither sets it, setup supplies `false` in Helm-managed Core configuration and retains other DPF settings. For an external site ConfigMap, verify the effective setting. |
| `--skip-vault` | Use **only** on a site that was installed without Vault, or that has completed the migration off it. This is not a pure skip: it drops the Vault install and unseal phases, removes the Vault resources from the `nico-prereqs` release at the end of the run, after nothing references Vault, and redeploys Core, RMS, Flow, and the site-agent with `site-issuer` certificates and the Core Vault settings disabled — on a Vault site that is a config change that requires the credential migration first, and it never uninstalls Vault. Pass it on every upgrade of such a site, or keep `NICO_SKIP_VAULT=true` set; the choice is not stored. Refer to [Installing without Vault](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#installing-without-vault). |
| `--install-vault` | Roll a `--skip-vault` site back to Vault, or override `NICO_SKIP_VAULT=true` left in the environment. |
| `--core-values <file>` | Use a per-site NICo Core values file (same as initial install). |
| `--flow-values <file>` | Use a per-site NICo Flow values file (same as initial install). Flow overrides applied outside `setup.sh` are reset by the upgrade unless they are in this file. |
| `--metallb-config <path>` | Use a site-specific MetalLB manifest or kustomize dir (same as initial install). |

### Estimated upgrade time

| Phase | Typical duration |
| ----- | ---------------- |
| Phases 1–1c (storage, postgres-operator, MetalLB) | 2–5 min |
| Phases 2–4 (cert-manager, Vault, unseal) | 1–3 min (Vault is already initialized and its pods are not restarted; with `--skip-vault`, cert-manager only) |
| Phase 5 (ESO + nico-prereqs) | 1–3 min |
| Phase 5b (DPF) | 3–10 min (depends on DPF version delta) |
| Phase 5c (RMS - unless `--skip-rms`) | 1-3 min (certificate issuance + rollout) |
| Phase 6 (NICo Core) | 3–8 min (includes DB migration Job) |
| Phases 7a–7i (NICo REST + site-agent) | 5–15 min (Temporal and DB migrations are the slowest steps) |

Total: typically **15–45 minutes** for a full upgrade with DPF.

## Post-upgrade verification

Run the same checks as after initial installation:

```bash
kubectl get pods -n nico-system
kubectl get pods -n nico-rest
kubectl get pods -n temporal
kubectl get pods -n vault                 # while a vault release is installed
kubectl get pods -n postgres
kubectl get pods -n metallb-system
kubectl get pods -n dpf-operator-system   # if DPF enabled
```

Verify the deployed image versions match the target tags:

```bash
kubectl get deployment -n nico-system nico-api \
    -o jsonpath='{.spec.template.spec.containers[0].image}'
```

Verify every LoadBalancer service in the cluster kept its VIP — an upgrade must not reassign them. Diff against the baseline captured in the pre-upgrade checklist (same stable namespace/name/VIP fields):

```bash
kubectl get svc -A -o jsonpath='{range .items[?(@.spec.type=="LoadBalancer")]}{.metadata.namespace}{"/"}{.metadata.name}{" "}{.status.loadBalancer.ingress[0].ip}{"\n"}{end}' \
    | diff pre-upgrade-vips.txt - && echo "VIPs unchanged"
```

Any diff output or a missing address means MetalLB reassigned or stopped advertising a VIP — check the MetalLB CRDs and site config objects (see the 2.0→2.1 note below) and the pins in `values/nico-core.yaml`.

Verify PostgreSQL has an elected leader and the cluster is running:

```bash
kubectl get postgresql -n postgres nico-pg-cluster -o jsonpath='{.status.PostgresClusterStatus}'
kubectl get pods -n postgres -l application=spilo,spilo-role=master
```

The first command should print `Running`; the second should show exactly one master pod in `Running` state.

Verify NICo Core is serving — hit the same HTTP health port the liveness probe uses (1080, exposed through the metrics Service):

```bash
kubectl run -i --rm --restart=Never --image=curlimages/curl upgrade-check \
  -n nico-system --quiet -- \
  -sf http://nico-api-metrics.nico-system.svc.cluster.local:1080/ >/dev/null && echo "nico-api healthy"
```

Then run the included health check, which covers the full stack (Vault when installed, cert-manager, ESO, MetalLB, `.forge` DNS records):

```bash
cd helm-prereqs/
./health-check.sh
```

## Moving credentials to Postgres

Migrating an existing site's credentials from Vault to Postgres is a configuration walk described in [Secrets Storage](../configuration/secrets-storage.md), and it can be folded into an upgrade window. Two points matter when you migrate:

- With `siteConfig.enabled: true`, applying changed `siteConfig.nicoApiSiteConfig` through Helm starts the chart's checksum rollout. External ConfigMap and KEK Secret changes follow different restart rules. For every path, complete the configuration, revision, pod, and startup checks in [Before You Start](../configuration/secrets-storage.md#before-you-start). A failed or timed-out Helm upgrade can already have changed pods or completed import; inspect the current state before retrying or rolling back.
- Establish the quiescence prerequisites in [Migrating an Existing Vault Site](../configuration/secrets-storage.md#migrating-an-existing-vault-site) before import. Drain applicable background and queued credential mutations, deletes, and external writers. Resume NICo credential writes through the Postgres-backed API only after every API pod still configured to write to Vault has terminated following step 3, **Read Postgres first**. Keep direct external Vault writers paused until retired or redirected to the Postgres-backed write path; changing the NICo writer does not redirect those clients. Keep deletions paused through retirement of Vault reads. The passive rotation flags and a pause on host ingestion do not fence every credential writer.

Once the writer is Postgres, the KEK backup above belongs in every pre-upgrade checklist.

Moving a site off Vault entirely, including certificate issuance and the Vault install itself, is a later step. Complete the credential migration on that page first, then follow [Installing without Vault](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#installing-without-vault) for the certificate flags, the issuer switch, and the `--skip-vault` rerun.

## Version-specific upgrade notes

### DPF Upgrade Source

`setup.sh` installs DPF v30.0.0, and NICo Core does not start with an older DPF operator. DPF supports an upgrade from the previous release only. The v30.0.0 operator accepts v26.8.x, or another v30.0.x build, as the installed version. Refer to the [DPF upgrade guide](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/operational-readiness/upgrades/README.md#supported-upgrade-path-n-1-policy).

A site on an older release, such as v26.4.0, must upgrade DPF to v26.8.x first. Without that step, the v30.0.0 operator sets the `PreUpgradeValidationReady` condition of the `DPFOperatorConfig` to `False` and leaves `status.version` unchanged. Preflight reports this case as an error before `setup.sh` changes the cluster. It makes this check when `NICO_DPF_IMAGE_TAG` is unset or names a tag on the v30.0 release line.

Do not bypass this error with `--ignore-preflight-errors`. `setup.sh` would install the v30.0.0 operator chart before the wait in phase 5b stops the run, and DPF does not support an operator downgrade. Refer to [Rollback](#rollback).

Upgrade DPF to v26.8.x as the [DPF v26.8.0 upgrade guide](https://github.com/NVIDIA/doca-platform/blob/f1b50e85122a3df6047708e41a8203f8cdce03a1/docs/public/operational-readiness/upgrades/README.md) and the [v26.8.0 upgrade notes](https://github.com/NVIDIA/doca-platform/blob/f1b50e85122a3df6047708e41a8203f8cdce03a1/docs/public/release-notes/v26.8.0.md#upgrade-notes) describe. DPF v26.8.0 lists Kamaji chart 1.4.0 and requires `spec.deploymentMode` in the `DPFOperatorConfig`. A NICo site uses `zero-trust`. From v26.8.0 the DPU cluster CoreDNS runs in the host cluster, so set `spec.coreDNS.upstreamNameservers` in the same step. Refer to [DPFOperatorConfig](dpf.md#32-dpfoperatorconfig).

Upgrade Kamaji to chart 1.4.0 before you upgrade the DPF operator chart. The upstream guide lists the [Helm prerequisites](https://github.com/NVIDIA/doca-platform/blob/f1b50e85122a3df6047708e41a8203f8cdce03a1/docs/public/getting-started/helm-prerequisites.md#prerequisites-overview) as a requirement and gives no Kamaji commands. Helm does not install or update the CRDs in the `crds/` directory of a chart during an upgrade. Chart 1.4.0 changes the `TenantControlPlane` and `DataStore` CRDs and adds the `KubeconfigGenerator` CRD, so apply the CRDs first:

```bash
crd_dir="$(mktemp -d)"
helm pull oci://ghcr.io/nvidia/charts/kamaji --version 1.4.0 --untar --destination "${crd_dir}" &&
  kubectl apply --server-side --field-manager=helmfile --force-conflicts -f "${crd_dir}/kamaji/crds" &&
  kubectl wait --for=condition=Established --timeout=60s -f "${crd_dir}/kamaji/crds" &&
  kubectl diff --server-side --field-manager=helmfile --force-conflicts -f "${crd_dir}/kamaji/crds" &&
  echo "Kamaji CRDs match the chart"
rm -rf "${crd_dir}"
```

Continue only when the output ends with `Kamaji CRDs match the chart`. Do not pipe the output of `helm show crds` to `kubectl`. Refer to [Kamaji CRDs After an Upgrade](#kamaji-crds-after-an-upgrade).

Then upgrade the `kamaji` Helm release. Use the Kamaji values file from the checkout of the NICo release that you are upgrading to.

With Helm 4, check how Helm applies the release before you upgrade it:

```bash
helm get metadata kamaji -n dpf-operator-system
```

Helm 4 keeps the apply method of the installed release. If the `APPLY_METHOD` line reports server-side apply, add `--force-conflicts` to the `helm upgrade` command. `setup.sh` creates the Kamaji `DataStore` with `kubectl apply` during the first install, so a server-side upgrade without the flag stops with a conflict on that object. In that case, run the same command again with the flag. If the line reports client-side apply, leave the flag out. Helm rejects `--force-conflicts` for a release that it applies client-side.

Run the upgrade from `helm-prereqs/` in that checkout:

```bash
helm upgrade kamaji oci://ghcr.io/nvidia/charts/kamaji --version 1.4.0 \
    --namespace dpf-operator-system --values operators/values/kamaji.yaml \
    --wait --timeout 10m
```

Do not replace the values file with `--reuse-values` or `--reset-then-reuse-values`. The values of the installed release pin the previous Kamaji controller image. The values file also keeps the self-signed etcd certificates, which the chart 1.4.0 defaults replace with cert-manager certificates. The upgrade restarts the Kamaji controller and the `kamaji-etcd` pods one at a time.

Verify the rollout before you upgrade the operator chart:

```bash
kubectl rollout status deployment/kamaji -n dpf-operator-system --timeout=300s
kubectl rollout status statefulset/kamaji-etcd -n dpf-operator-system --timeout=600s
kubectl get tenantcontrolplanes -A
```

Both `kubectl rollout status` commands must end without an error. Repeat the last command until it lists every `TenantControlPlane` with the status `Ready`. A site without a `TenantControlPlane` prints `No resources found`. `setup.sh` later syncs the same chart version with the same values file, so it does not change Kamaji again.

For a v26.8.0 bridge upgrade, keep `--reset-then-reuse-values` in the upstream Helm command for the DPF operator chart and set both `--version v26.8.0` and `--set-string controllerManager.image.tag=v26.8.0`. The NICo installer saves the operator image tag in the Helm release values. Helm reuses that value unless you override it, so a v26.4.0 installation can continue running the v26.4.0 operator after the chart upgrade.

Verify that the DPF operator Deployment rolls out and `DPFOperatorConfig.status.version` reports v26.8.x before running `setup.sh` for v30.

When `status.version` reports v26.8.x, follow the upstream [DPU hold checks](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/operational-readiness/upgrades/README.md#dpus-and-the-upgrade) before running `setup.sh` to upgrade to v30. A v26.8.x source can hold new DPUs in `Pending` and exempt them from upgrade validation. The exemption for a DPU held in `NodeEffect` starts with a v30 source. If you upgrade from v26.8.x, release applicable `hold` node effects before starting the upgrade so those DPUs can reach `Ready` or `Error`. Leave holds in place during the rollout. Releasing a hold mid-upgrade can let a DPU provision using a mix of old and new components.

The preflight check of the installed version reports a warning in three cases: preflight cannot read the installed version, the `DPFOperatorConfig` has no `status.version`, or `status.version` is a prerelease of the image tag, such as `v30.0.0-rc.4` for the tag `v30.0.0`. In the first two cases, preflight has not checked the installed version, so continue only when the installed DPF is on v26.8.x or v30.0.x. In the third case, NICo Core does not start on a prerelease of the release that it requires, and the wait in phase 5b does not end on that version.

In phase 5b, `setup.sh` polls `DPFOperatorConfig` for a nonempty `status.version` that matches `status.targetVersion`. If the reported version and the operator image tag both start with a release, setup also checks that the reported version meets the image tag's release floor. An existing matching pair can satisfy these checks if it already meets the floor. Setup uses a 10-minute polling deadline. If the wait times out, setup prints both versions and stops before deploying Core. It also prints any conditions that are not `True`, such as `PreUpgradeValidationReady`, except in the prerelease case below. Resolve the reported condition and rerun `setup.sh`. This recovery does not require `clean.sh`.

A reported prerelease of the release in the image tag, such as `v30.0.0-rc.4` for the tag `v30.0.0`, meets the floor only if the tag carries the same prerelease. If the wait times out on such a version and the operator has recorded no other target, setup prints the remedy instead of the conditions. Use an operator image built with a plain release `TAG`, pushed under an image tag that the cluster has not run, and set `NICO_DPF_IMAGE_TAG` to that tag. Refer to [DPF images and registries](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#dpf-images-and-registries).

### Kamaji CRDs After an Upgrade

Helm installs the `crds/` directory of a chart on first install only. In phase 5b, the `kamaji` and `maintenance-operator` releases therefore have a helmfile `presync` hook. The hook pulls the chart and applies its `crds/` directory with server-side apply before the release syncs.

In v2.4.0 and v2.4.1, the hook does not run. A site that moved from Kamaji chart 1.2.0 to chart 1.4.0 with one of those releases has the CRDs of chart 1.2.0. The DPF Kamaji cluster manager reports `.spec.writePermissions: field not declared in schema`.

[PR #10112](https://github.com/dsx-ai-factory/infra-controller/pull/10112) made the hook run. That hook passed the output of `helm show crds` to `kubectl`. When that output has no `---` line between the CRDs, `kubectl` applies only `tenantcontrolplanes.kamaji.clastix.io`. On such a site, the Kamaji controller logs `cannot reconcile since DataStore is not ready`, and the DPU cluster `TenantControlPlane` stays at its earlier Kubernetes version.

Kamaji chart 1.4.0 ships three CRDs. In both cases, the site is missing the `kubeconfiggenerators.kamaji.clastix.io` CRD. To check for it, run the following command:

```bash
kubectl get crd kubeconfiggenerators.kamaji.clastix.io
```

`helm list -n dpf-operator-system` shows the chart of the `kamaji` release. If that chart is `kamaji-1.4.0` and the command above reports `NotFound`, the site does not have all three CRDs. To apply them, pull and unpack the chart, and apply its `crds/` directory. Use the chart and version of the `kamaji` release in `helm-prereqs/helmfile.yaml`:

```bash
crd_dir="$(mktemp -d)"
helm pull oci://ghcr.io/nvidia/charts/kamaji --version 1.4.0 --untar --destination "${crd_dir}" &&
  kubectl apply --server-side --field-manager=helmfile --force-conflicts -f "${crd_dir}/kamaji/crds" &&
  kubectl wait --for=condition=Established --timeout=60s -f "${crd_dir}/kamaji/crds" &&
  kubectl diff --server-side --field-manager=helmfile --force-conflicts -f "${crd_dir}/kamaji/crds" &&
  echo "Kamaji CRDs match the chart"
rm -rf "${crd_dir}"
```

Each command runs only when the one before it succeeded. `kubectl diff` compares all three CRDs on the cluster with the chart and prints nothing when they match. The repair is complete only when the output ends with `Kamaji CRDs match the chart`. If that line is missing, correct the reported error and run the block again.

Do not pipe the output of `helm show crds` to `kubectl`. `kubectl` can read that output as one document and apply only the last CRD.

### Upgrades That Introduce Automatic Site IP Block Reconciliation

Before upgrading, re-add any removed fabric range whose IP Block you need to keep.
Renaming a Site IP Block no longer prevents deletion when its range is removed
from the Site configuration. Compatible manually created IP Blocks with the same
range and routing type as a current or removed fabric prefix are also managed by
the Site configuration. A Site-managed IP Block whose range is no longer configured
moves to `Deleting`, blocking new Allocations and resizing, and is deleted once it
is no longer in use.

If an IP Block remains `Deleting` after its Allocations are deleted, follow the
manual cleanup guidance in
[Creating Site IP Blocks](/infra-controller/rest-api-reference/getting-started#creating-site-ip-blocks).

Upgrade the Site Agent in the same rollout as the REST API. Site IP Blocks then
follow the Site's `site_fabric_prefixes` through the Site Agent's inventory instead
of the Site configuration report. Until a Site's Site Agent is upgraded, adding,
removing, or resizing a fabric prefix on that Site does not change its IP Blocks.

Site configuration inventory runs started before the REST upgrade can fail during
the rollout. Subsequent scheduled runs resume Site metadata updates.

The Site Agent needs NICo Core `2.1.0` or later. With an older Core, collection fails
and IP Blocks are left unchanged.

### UFM Certificate-Directory Passwords Are No Longer Supported

A UFM password that names a certificate directory is no longer supported and is
now sent to UFM as a token, so UFM rejects it. Before upgrading, replace that
credential in one of these ways:

- Set a valid UFM token.
- Use the default SPIFFE client certificate: give the fabric an empty password
  in a source that returns it. That is Vault, or the environment or file source
  with `ufm_source` set to `"local_first"` or `"local"`. UFM must trust that
  certificate; see
  [Client Authentication (mTLS)](../playbooks/ib_runbook.md#client-authentication-mtls).

Do not clear the password in Postgres. Postgres reads an empty password as no
credential, so UFM client creation fails and the fabric monitor cannot load the
fabric.

Consider these compatibility details:

- Set `auth` only after Core runs a version that supports it; an earlier version
  rejects the unknown setting and fails to start.
- After upgrading, a site that stores credentials in Postgres and wants the
  client certificate sets `auth = "client_certificate"`.
- `credential delete-ufm` now removes the UFM credential from the configured
  writer backend. It no longer stores an empty password, so on Vault it no
  longer switches UFM to the client certificate. An empty password already
  stored keeps selecting the client certificate while `auth` is not set. To use
  the client certificate, set `auth = "client_certificate"`.
- On a site that stores credentials in Vault, `credential delete-ufm` needs the
  updated Vault policy from helm-prereqs, which grants metadata deletion only
  for the default fabric's UFM auth key. Until it is applied, the command fails
  with a permission error.
- Setting `auth` takes effect when Core restarts.

See [UFM Ownership Policy](../configuration/credential-sources.md#ufm-ownership-policy).

### Upgrades That Introduce Asynchronous Peering Deletion

Follow these steps the first time you upgrade to the peering deletion behavior
added in [#6917](https://github.com/dsx-ai-factory/infra-controller/pull/6917).
You can upgrade directly; no intermediate release is required.

The new API waits for DPUs to stop allowing a peering before deleting it. An
old API can still tell those DPUs to allow the connection, making the new API
mistakenly treat deletion as finished. Stop every old API before starting any
new one. The Helm chart's default `RollingUpdate` can run both versions at once,
even with just one replica.

During your API maintenance window:

1. Record the namespace, Deployment name, and desired replica count for every
   `nico-api` Deployment serving the site. Pause any automation that would
   restore the old replicas during the maintenance window.
1. Scale those Deployments to zero. Wait for all old API pods and any API
   processes outside those Deployments to exit and their requests to drain.
1. Run the normal upgrade with the new image and desired replica count. With
   `setup.sh`, set `nico-api.replicas` in the Core values file to that count.
   Phase 6 runs the Core migration Job and starts the new API pods. Keep the
   old processes stopped.
1. Check the API pods in each namespace before restoring automation:

   ```bash
   kubectl get pods -n <namespace> -l app.kubernetes.io/name=nico-api \
     -o 'custom-columns=NAME:.metadata.name,IMAGE:.spec.containers[*].image'
   ```

   Every expected API pod must be present, and its `nico-api` container must use
   the new image. The selector uses the chart's default name; replace `nico-api`
   if you set `nameOverride`. For API processes outside those Deployments,
   check their container image or executable version through their service
   manager, and confirm that every old process has stopped. Follow the
   [peering deletion guide](vpc/vpc_peering_management.md#deleting-vpc-peering-connections)
   to confirm any pending deletions finish.

Do not roll back to an API that lacks this behavior. It deletes peerings without
waiting for the DPUs, and restoring a database backup does not undo their network
changes. For the network-version and migration details, refer to the
[configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#vpc-peering-deletion).

### Upgrades That Fix the RMS Certificate Reissue Loop

Follow these steps the first time you upgrade a Vault-backed site where an
earlier version of `setup.sh` issued the RMS certificate from
`vault-nico-issuer` with `renewBefore: 720h`.

**Impact:** cert-manager reissues `rack-manager/rms-api-server-certificate`
without pause. The Certificate revision grows by tens per minute, and one
`CertificateRequest` stays in the `rack-manager` namespace for every revision.

**Root cause:** The RMS values requested a 1-year certificate with
`renewBefore: 720h` from `vault-nico-issuer`. The Vault PKI role caps every
lifetime at 720 hours, so each certificate was due for renewal the moment it
was issued.

**How setup handles it:** Phase 5c now issues the RMS certificate from
`site-issuer` for 1 year, with no fixed `renewBefore`. cert-manager reissues
the certificate once, and the loop ends. `setup.sh` does not delete the old
`CertificateRequest` resources and does not restart RMS. A run with
`--skip-rms` skips phase 5c and leaves the loop running.

Before the upgrade, confirm that Vault PKI and `site-issuer` use the same CA.
Read `spec.ca.secretName` on `ClusterIssuer/site-issuer`, then compare that
Secret's CA certificate with the certificate used by the Vault PKI role. For
the reference `site-root` Secret, follow step 3 of
[Moving an existing Vault site](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#moving-an-existing-vault-site).
If the issuers do not use the same CA, run the upgrade with `--skip-rms` and
handle the CA change as a separate migration.

The following commands print the fingerprint of the CA certificate in the
Secret that `site-issuer` names, and then the fingerprint of the certificate
that the Vault PKI role signs with. They use the default names from step 3:
the `cert-manager` and `vault` namespaces, the `nicoca` mount, and the
`nico-cluster` role.

```bash
(
  set -euo pipefail
  ca_secret="$(kubectl get clusterissuer site-issuer -o jsonpath='{.spec.ca.secretName}')"
  [ -n "${ca_secret}" ] || { echo "Error: site-issuer names no CA Secret." >&2; exit 1; }
  echo "site-issuer CA Secret: ${ca_secret}"
  kubectl get secret "${ca_secret}" -n cert-manager -o jsonpath='{.data.tls\.crt}' | base64 -d |
    openssl x509 -noout -fingerprint -sha256
  kubectl get secret vaultroottoken -n vault -o jsonpath='{.data.token}' | base64 -d |
    kubectl exec -i -n vault vault-0 -c vault -- sh -c '
      set -eu
      export VAULT_TOKEN="$(cat)" VAULT_SKIP_VERIFY=1
      issuer="$(vault read -field=issuer_ref nicoca/roles/nico-cluster)"
      vault read -field=certificate "nicoca/issuer/${issuer}"' |
    openssl x509 -noout -fingerprint -sha256
)
```

The two fingerprints must be identical. `nico-api` keeps its certificate from
`vault-nico-issuer`, so RMS and `nico-api` accept each other only when both
issuers sign with the same CA. The subshell stops at the first failed command,
so a failed read never prints two fingerprints. For a Secret other than
`site-root`, also run the public-key and Ready commands from step 3 of that
procedure, with the name of that Secret in place of `site-root`. They confirm
that the Secret holds the matching private key and that `site-issuer` is Ready.

After the upgrade:

1. Confirm that the loop has ended. Run this command twice, one minute apart:

   ```bash
   kubectl -n rack-manager get certificate rms-api-server-certificate \
     -o jsonpath='{.spec.issuerRef.name} {.status.revision} {.status.notBefore} {.status.notAfter} {.status.renewalTime} renewBefore={.spec.renewBefore}{"\n"}'
   ```

   Both runs must print `site-issuer` and the same revision. `notAfter` is
   one year after `notBefore`, and `renewalTime` is about eight months after
   `notBefore`. The line ends with `renewBefore=` and no value.

   If the command prints `vault-nico-issuer`, update the site's copy of
   `helm-prereqs/values/rms.yaml`. On a Vault site, `setup.sh` takes the RMS
   issuer from that file. Copy the full `certificates.issuerRef` from the
   shipped file (`name: site-issuer`, `kind: ClusterIssuer`, and
   `group: cert-manager.io`), set `certificates.renewBefore` to `""`, and
   rerun `setup.sh`.

   If the renewal time differs from the expected time, check whether the live
   Certificate still sets `spec.renewBefore`. A Helm 4 upgrade can preserve
   a field owned by another field manager. If the field is present, remove it
   and repeat the check:

   ```bash
   kubectl -n rack-manager patch certificate rms-api-server-certificate \
     --type=merge -p '{"spec":{"renewBefore":null}}'
   ```

1. Restart RMS, which reads its TLS material only at startup:

   ```bash
   kubectl -n rack-manager rollout restart deployment/rms-api-server
   kubectl -n rack-manager rollout status deployment/rms-api-server
   ```

   Restart RMS even if you did not observe the loop. The running process
   serves the previous certificate until it restarts. Restart before that
   certificate's `notAfter` time.

   After the rollout, verify that `nico-api` can make an authenticated
   request to RMS. For example, run
   [`nico-admin-cli backend rms status`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/backend/backend-rms-status.md),
   which sends a request to RMS through `nico-api`. The status must be
   `connected`.

1. Delete the old `CertificateRequest` resources of the RMS Certificate. This
   program needs `jq`, which `setup.sh` already requires. It reads the
   requests in the namespace 500 at a time. It deletes, by name, only the
   requests that the Certificate owns, matched by its unique identifier (UID),
   and that have a revision lower than the current revision. It keeps the
   current request and the requests of every other Certificate.

   ```bash
   (
     set -euo pipefail
     ns=rack-manager
     cert=rms-api-server-certificate
     list="/apis/cert-manager.io/v1/namespaces/${ns}/certificaterequests?limit=500"
     fail() { echo "Error: $1" >&2; exit 1; }
     state="$(kubectl -n "${ns}" get certificate "${cert}" -o jsonpath='{.metadata.uid} {.status.revision}')" ||
       fail "could not read Certificate ${cert}."
     uid="${state%% *}"
     revision="${state##* }"
     [ "${revision:-0}" -gt 0 ] 2>/dev/null || fail "Certificate ${cert} has no issued revision."
     deleted=0
     token=""
     while :; do
       page="$(kubectl get --raw "${list}${token:+&continue=${token}}")" && [ -n "${page}" ] ||
         fail "could not list the CertificateRequest resources."
       names="$(jq -r --arg uid "${uid}" --argjson revision "${revision}" '
         .items[]
         | select(.metadata.deletionTimestamp == null)
         | select(any(.metadata.ownerReferences[]?; .uid == $uid))
         | select((.metadata.annotations["cert-manager.io/certificate-revision"] | tonumber? // $revision) < $revision)
         | .metadata.name' <<< "${page}")" || fail "could not read the list of CertificateRequest resources."
       token="$(jq -r '.metadata.continue // ""' <<< "${page}")"
       if [ -n "${names}" ]; then
         xargs kubectl -n "${ns}" delete certificaterequests.cert-manager.io --ignore-not-found --wait=false \
           <<< "${names}" > /dev/null || fail "a delete failed."
         deleted=$((deleted + $(grep -c . <<< "${names}")))
         echo "Requested deletion of ${deleted} CertificateRequest resources so far."
         token=""
       elif [ -z "${token}" ]; then
         break
       fi
     done
     if [ "${deleted}" -eq 0 ]; then
       echo "Nothing to delete: no CertificateRequest of ${cert} is older than revision ${revision}."
     else
       echo "Done: requested deletion of ${deleted} CertificateRequest resources older than revision ${revision}."
     fi
   )
   ```

   A successful run ends with a line that starts with `Done:` or, if no
   request is eligible, `Nothing to delete:`. The count records deletion
   requests. Resources with finalizers can remain until those finalizers are
   removed. A failed read or delete prints a line that starts with `Error:`
   and exits nonzero. Fix the cause, then rerun the program.

   A site that ran the loop for several days holds hundreds of thousands of
   these resources, so the cleanup can take a long time. A `continue` token
   expires after a short time. The program starts a new list after each batch
   that it deletes, so it never uses a token from before a delete. The deleted
   resources free etcd space only after compaction and defragmentation.

<a id="24--25-kea-30-lts"></a>

### Upgrading from Kea 2.2 to Kea 3.0 LTS

Sites using the chart-generated IPv4 catch-all with existing subnet ID `1` can upgrade directly, without a preparation release or Core database change. Check the lease storage and advertised server identifier, deploy the matching chart configuration and image, then verify a client through its relay. Stock lease storage is pod-local. Plan how active leases will survive before replacing the pod. Follow the [direct upgrade checklist](../provisioning/kea-lts-upgrade.md#direct-upgrade) for the rollout and any site-specific steps. [Issue #8084](https://github.com/dsx-ai-factory/infra-controller/issues/8084) tracks the migration.

### Bundled Keycloak Major Version Upgrade

`setup.sh` moves the bundled Keycloak from `24.0` to `26.8.3`. Keycloak `26.8.3` includes the fixes for `CVE-2026-127227` and `CVE-2026-114461`. Keycloak published no fixed `24.x` image. This note applies to a Site where `nico-rest-api.config.keycloak.enabled` is `true` in `helm-prereqs/values/nico-rest.yaml`, which is the default. With `enabled: false`, `setup.sh` skips the Keycloak phase.

`CVE-2026-127227` concerns a realm with an identity provider. The bundled `nico` realm has none.

**Impact:**

- Keycloak migrates the `keycloak` database the first time `26.8.3` starts. Keycloak does not support an older version on a migrated database, so take the dump in [Back up the databases](#back-up-the-databases) before the upgrade.
- The Keycloak Deployment uses the `Recreate` strategy, so the `24.0` pod stops before the `26.8.3` pod starts. Keycloak issues no tokens until the new pod is Ready.
- Keycloak serves `/health/ready` and `/health/live` on the management port `9000`. A request to them on port `8080` gets `404`. The Deployment's probes use port `9000`. Update any monitor of your own that reads those paths on port `8080`.
- The Deployment sets the admin user with `KC_BOOTSTRAP_ADMIN_USERNAME` and `KC_BOOTSTRAP_ADMIN_PASSWORD`, which replace `KEYCLOAK_ADMIN` and `KEYCLOAK_ADMIN_PASSWORD`. The admin user of an existing realm keeps its password.
- `setup.sh` stops in phase 7d with a nonzero exit status when it cannot assign the client scopes in the existing realm. A Site that changed the Keycloak admin password, or replaced the admin user, must pass the current ones to `setup.sh`. Refer to [Client Scopes in an Existing Realm](#client-scopes-in-an-existing-realm).
- A realm with an identity provider loses each provider's `kc.org.domain` entry. Refer to [Identity Providers](#identity-providers).

#### Client Scopes in an Existing Realm

Keycloak `26.8.3` reads two client scopes that the clients of a realm created on `24.0` might not have. `--import-realm` skips a realm that already exists, so `setup.sh` runs `helm-prereqs/keycloak/reconcile-client-scopes.sh` in the Keycloak pod after the rollout. The realm and the client come from `nico-rest-api.config.keycloak.realm` and `nico-rest-api.config.keycloak.clientID` in `helm-prereqs/values/nico-rest.yaml`, which are `nico` and `nico-rest` by default. The script assigns these client scopes in that realm:

| Client scope | Assigned to | Effect without it |
| --- | --- | --- |
| `service_account` | Every client with service accounts enabled, as a default scope | Keycloak leaves the `client_id` claim out of the token of a client that requested no token before the upgrade, so `nico-rest-api` does not treat that client as a service account |
| `kc-admin-api` | The `keycloak.clientID` client, as an optional scope unless it already holds the scope as a default | `nico-rest-api` cannot get a token that the Keycloak Admin API accepts. The Admin API answers `401`, so email login through an identity provider fails |

The script reads each assignment back and exits with a nonzero status if one is missing. Running it again changes nothing. Keycloak ignores a default assignment of a scope that a client holds as optional, so the script moves `service_account` from a client's optional scopes to its default scopes. A client that holds `kc-admin-api` as a default scope keeps it that way.

The script runs in the Keycloak that `setup.sh` deploys. `setup.sh` takes the realm and the client from the values file only when `nico-rest-api.config.keycloak.baseURL` names that Keycloak's Service, such as `http://keycloak.nico-rest:8082`. When `baseURL` names another Keycloak, `setup.sh` assigns the scopes in the bundled `nico` realm, with `nico-rest` as the client. Assign the scopes in the table above in that other Keycloak yourself.

Before applying the Keycloak Deployment, `setup.sh` reads the script and the first line of the password file, when set, stopping the run before the database migrates if either is unreadable or empty. If the script fails after the rollout, `setup.sh` prints an error and exits with the script's status, before the phases that follow 7d. Keycloak itself is running at that point. `setup.sh` then offers to run `clean.sh`, which removes what the installer deployed. **Answer `N` during an upgrade.** Fix the cause and run `setup.sh` again. Every run logs in to Keycloak before it checks the assignments, so it needs valid admin credentials even when the scopes are already in place.

The script logs in to the `master` realm as the admin user that the Deployment sets, with `KC_BOOTSTRAP_ADMIN_PASSWORD` from the pod. That login fails on a Site that changed the admin password or replaced the admin user. On such a Site, set these variables for every `setup.sh` run:

| Variable | Value |
| --- | --- |
| `KEYCLOAK_ADMIN_PASSWORD_FILE` | Absolute path of a file that holds the current admin password on its first line. `setup.sh` changes directory before it reads the file, so a relative path can point somewhere else. Keep the file readable by your user only. `setup.sh` sends its content to the script on stdin, so the password appears in no argument list |
| `KEYCLOAK_ADMIN_USERNAME` | The admin's user name, when it is not the one in the Deployment |

```bash
export KEYCLOAK_ADMIN_PASSWORD_FILE=/path/to/keycloak-admin-password
```

To run only the script, use a Bash shell at the repository root. In both commands, replace `nico` and the trailing `nico-rest` after `reconcile-client-scopes` with `realm` and `clientID` from `nico-rest-api.config.keycloak` in `helm-prereqs/values/nico-rest.yaml` when `baseURL` names this Keycloak (`nico` and `nico-rest` by default). The `nico-rest` after `-n` is the Kubernetes namespace (`keycloak.namespace` in `helm-prereqs/values.yaml`). The first two lines stop the command when the script cannot be read, since an empty command in the pod exits `0`:

```bash
script=$(cat helm-prereqs/keycloak/reconcile-client-scopes.sh) &&
  test -n "$script" &&
  kubectl exec -n nico-rest deployment/keycloak -- \
    bash -c "$script" reconcile-client-scopes nico nico-rest
```

With the current admin password:

```bash
script=$(cat helm-prereqs/keycloak/reconcile-client-scopes.sh) &&
  test -n "$script" &&
  kubectl exec -i -n nico-rest deployment/keycloak -- \
    bash -c "$script" reconcile-client-scopes nico nico-rest \
    --password-stdin < /path/to/keycloak-admin-password
```

Add `--admin-user <name>` before `--password-stdin` for another admin user.

`nico-rest-api` requests `kc-admin-api` only for the token it uses to look up identity providers. While `nico-rest` holds the scope as optional, the tokens Keycloak issues for user logins through `nico-rest` carry neither that scope nor the Admin API audience. A `nico-rest` that holds the scope as a default keeps it, so its user login tokens carry both.

Email login needs two more things. The service account of the configured REST client (`nico-rest` by default) needs permission to list identity providers in that realm, such as the `view-identity-providers` role of the `realm-management` client. The bundled realm does not grant it, so the Admin API answers `403` until an operator does. Email login also needs the `nico-rest-api` image of the same release, because an earlier image does not request the scope.

#### Changed Behavior

- The token endpoint answers a wrong username or password with HTTP `400` and `invalid_grant`. Keycloak `24.0` answered with `401`. `nicocli login` reports `authentication failed (HTTP 400, invalid_grant)`.
- `kcadm.sh` does not read a password from a heredoc or a pipe. It fails with `Console is not active, but password is required`. Use the prompt or the `KC_CLI_PASSWORD` environment variable, as [Opening an Admin Session](../configuration/tenant-management-keycloak.md#opening-an-admin-session) describes.
- Keycloak rejects a client update that sets `client.session.idle.timeout` above the realm's `ssoSessionIdleTimeout`, or `client.session.max.lifespan` above the realm's `ssoSessionMaxLifespan`. Keycloak `24.0` accepted both. A client that already stores such an override keeps issuing tokens after the upgrade. However, Keycloak rejects every later update of that client, whatever it changes, until both overrides are at or below the realm's values. To find those clients, list the overrides in your realm (`-r nico` by default) and compare them with the realm's values from [Check the Current Values](../configuration/tenant-management-keycloak.md#check-the-current-values):

  ```bash
  /opt/keycloak/bin/kcadm.sh get clients -r nico \
    --fields 'clientId,attributes(client.session.idle.timeout,client.session.max.lifespan)' \
    --format csv --noquotes
  ```

#### A Realm File of Your Own

The reconcile step covers a realm that already exists. A Site that imports its own realm file into an empty database needs the same scopes in that file, because a client that lists `defaultClientScopes` gets only the scopes listed:

- Every client needs `basic`. Without it, the token has no `sub` claim, so `nico-rest-api` answers `401 Invalid authorization token, could not find subject ID in claim`.
- A client with service accounts enabled needs `service_account`.
- The client that `nico-rest-api` uses needs `kc-admin-api` in `optionalClientScopes` for email login through an identity provider.

Compare the file with `helm-prereqs/keycloak/realm-configmap.yaml`.

#### Identity Providers

The bundled realm has no identity provider. This section applies to a realm where an operator added one for email login.

The upgrade removes the `kc.org.domain` entry from the configuration of every identity provider. `nico-rest-api` uses that entry to match an email domain to an identity provider, so `POST /auth/login` with an email fails with `Failed to initiate authentication` until the entry is restored.

Before the upgrade, [open an admin session](../configuration/tenant-management-keycloak.md#opening-an-admin-session) in the `24.0` pod and record the domain of each identity provider. Log in at the password prompt, because `kcadm` on `24.0` does not read `KC_CLI_PASSWORD`. Keep the output outside the pod, since the rollout replaces the pod.

The examples below target the bundled `nico` realm. Set `-r` on both the export and the restore to the realm that holds your identity providers (`nico-rest-api.config.keycloak.realm` in `helm-prereqs/values/nico-rest.yaml` when `baseURL` names the bundled Keycloak). Keep `master` as the admin login realm.

The command requests `100` identity providers per page. Repeat it with `--offset 100`, `--offset 200` and so on until it prints an empty list:

```bash
/opt/keycloak/bin/kcadm.sh get identity-provider/instances -r nico \
  --offset 0 --limit 100 \
  --fields 'alias,config(kc.org.domain)'
```

After the rollout, open a new admin session in the `26.8.3` pod. Set the entry again on each identity provider that had one, using its alias and the recorded domain:

```bash
IDP_ALIAS=acme-corp-oidc
IDP_DOMAIN=acme-corp.example

/opt/keycloak/bin/kcadm.sh update "identity-provider/instances/$IDP_ALIAS" -r nico \
  -s "config.\"kc.org.domain\"=$IDP_DOMAIN"
```

Email login also needs the `kc-admin-api` client scope and the permission to list identity providers from [Client Scopes in an Existing Realm](#client-scopes-in-an-existing-realm). `nico-rest-api` reads only the first `100` identity providers of the realm, so a domain on a provider beyond those does not match even after it is set again. With these in place, a first login, a repeat login by a linked user and a login whose email matches an existing local account behave as they did on `24.0`.

Keycloak changed other parts of identity brokering between `24.0` and `26.8.3`. Review the [Keycloak upgrading guide](https://www.keycloak.org/docs/latest/upgrading/index.html#migration-changes) for a realm that sets `trustEmail` or uses identity provider mappers to grant roles.

#### Verify the Upgrade

Leave the pod shell. From the repository root on your workstation, confirm the image and the rollout, then request a token. The example and expected output use the bundled `ncx-service` client in realm `nico` and namespace `nico-rest`:

```bash
kubectl -n nico-rest rollout status deployment/keycloak --timeout=180s
kubectl -n nico-rest get deployment keycloak \
  -o jsonpath='{.spec.template.spec.containers[0].image}{"\n"}'

TOKEN=$(helm-prereqs/keycloak/get-token.sh)
```

To verify another realm, service account client or namespace, set `KEYCLOAK_REALM`, `KEYCLOAK_CLIENT_ID`, `KEYCLOAK_CLIENT_SECRET` or `KEYCLOAK_NS` in the environment for `get-token.sh` (and update `-n` on `kubectl`).

Decode the token and confirm it carries both `sub` and `client_id`:

```bash
printf '%s' "$TOKEN" \
  | cut -d. -f2 \
  | tr '_-' '/+' \
  | awk '{ while (length($0) % 4) $0 = $0 "="; print }' \
  | base64 --decode \
  | grep -oE '"(sub|client_id)":"[^"]+"'
```

The output has a `sub` entry and `"client_id"` set to the client you requested (`"ncx-service"` by default).

To return to `24.0`, restore the `keycloak` database from the dump before deploying the prior release, as [Rollback](#rollback) describes.

### 2.4 → 2.5: Keycloak service account orgs are required

**Impact:** A deployment with `keycloak.serviceAccount: true` fails to start unless it also lists `keycloak.serviceAccountOrgs`, with exactly one org in disconnected mode. The `helm-prereqs` values already list `ncx`. Before upgrading a deployment that uses its own values file, list each org whose client holds both `PROVIDER_ADMIN` and `TENANT_ADMIN`:

```yaml
nico-rest-api:
  config:
    keycloak:
      serviceAccount: true
      serviceAccountOrgs: [ncx]
```

Only a client in a listed org is a service account, and only for requests to that org. A client credentials token from any other client is now authorized by its roles in the requested org, like a user token. That includes `serviceAccount: false`, where it used to get `401`. A disconnected config with more than one `isServiceAccount: true` claim mapping across custom issuers also fails to start.

In connected mode, `serviceAccountOrgs` can list more than one org. Custom issuer `isServiceAccount` mappings, which used to require disconnected mode, are now accepted in connected mode with no limit on their number.

### 2.4 → 2.5: Firmware upgrade timeout based on time Scout polled for task

In NICo versions prior to 2.5, the timeout clock for a firmware upgrade starts when the controller creates the task, even though Scout has not yet received the task and is *not guaranteed to do so*. In version 2.5, the timeout clock resets to zero the first time Scout polls the controller and receives the task.

**Impact:** In a situation that meets all of the following conditions, the newer Core marks a pending task as timed out, unless the last Scout contact time happens to fall within 30 minutes of upgrade task creation:

- A firmware upgrade task is created prior to a NICo upgrade
- Scout successfully receives the task
- The actual firmware upgrade begins but does not complete

This situation delays the upgrade process before it completes, since the result of the ongoing firmware upgrade will be discarded, and a potentially unnecessary retry will be triggered.

### 2.4 → 2.5: Drive firmware and upgrade scripts need an upgraded Site

NICo 2.5 adds `Drive` components and the `upgradeScript` field to the Host Firmware Config API. A Site applies them only after both its Core and its Site Agent run 2.5.

**Impact:** Until then, a Host Firmware Config request to that Site behaves as follows:

- A request with a `Drive` component fails with HTTP 400, and the error reports an unknown or missing component type rather than the drive.
- In a request without a `Drive` component, an `upgradeScript` is dropped without an error: the request succeeds, and the response shows the version without its script.

Finish upgrading a Site's Core and Site Agent before configuring drive firmware or upgrade scripts for it. Refer to [Drive firmware through the API](../operations/firmware-updates/configuration.md#drive-firmware-through-the-api).

### 2.3 → 2.4: Standalone Temporal/Keycloak PostgreSQL deprecated

<Warning>
The standalone `postgres` StatefulSet for the Temporal and Keycloak databases is deprecated. Support for it will be removed in `2.5`. Sites still on it are highly encouraged to migrate to `nico-pg-cluster`, which already holds the NICo Core and REST databases. Follow the [migration guide](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#migrating-an-existing-sites-data) to move them.
</Warning>

Before 2.4, `temporal.useHaPostgres` and `keycloak.useHaPostgres` in `helm-prereqs/values.yaml` defaulted to `false`, so every new Site got the StatefulSet. They now default to `auto`. With `auto`, both databases are created in `nico-pg-cluster`, but their location is left unchanged for an existing Site. So an existing Site needs no changes for the upgrade, and a new Site only gets the StatefulSet when a value is set to `false`. With `postgresql.enabled: false`, `nico-pg-cluster` is an external or out-of-band PostgreSQL, so `auto` means `false` unless the databases are already there. Such a Site can move them with `true` once it provisions them, as [Using an external or out-of-band PostgreSQL](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#using-an-external-or-out-of-band-postgresql) describes. Copying existing data from the StatefulSet onto an external or out-of-band PostgreSQL is not supported in 2.4. Support is tracked in [#7989](https://github.com/dsx-ai-factory/infra-controller/issues/7989). While either database stays on the StatefulSet, preflight warns that it is deprecated, and `setup.sh` repeats the warning at the end of the run.

On an existing Site, the new `temporal`, `temporal_visibility`, and `keycloak` databases on `nico-pg-cluster` stay empty and unused until it migrates. To migrate, set `temporal.useHaPostgres`, `keycloak.useHaPostgres`, or both to `true`, because `auto` never moves an existing database. Then run the migration script with the matching `--db temporal`, `--db keycloak`, or `--db both`, as the [migration guide](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#migrating-an-existing-sites-data) describes. `setup.sh` will not move a database off the StatefulSet until the script has copied it. A values file copied from an earlier release may still set `false`. That keeps the databases on the StatefulSet and creates nothing on `nico-pg-cluster`. Once a database is on `nico-pg-cluster`, preflight refuses `false`, because there is no supported way back. After both have moved, `setup.sh` leaves the StatefulSet and its data in place, so remove them as [Removing the standalone StatefulSet](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/README.md#removing-the-standalone-statefulset) describes.

### 2.2 → 2.3: Core components are mandatory

**Impact:** The core NICo subcharts (`nico-api`, `nico-bmc-proxy`, `nico-dhcp`, `nico-dns`, `nico-hardware-health`, `nico-pxe`, `nico-ssh-console-rs`) no longer have `<chart>.enabled` toggles - they are unconditional dependencies in `helm/Chart.yaml` and always install. A site values file (including one passed using `setup.sh --core-values`) that still sets a core `<chart>.enabled` key, whether `true` or `false`, keeps working: the key is ignored and the component installs. No values changes are required for the upgrade. If a site previously disabled a core component (for example, a DHCP or BMC proxy provided externally), plan for the in-cluster component to appear after the upgrade. Optional services (`nico-dsx-exchange-consumer`, `nico-ntp`, `unbound`) keep their toggles.

NICo Flow is also mandatory within the REST install: `--skip-flow` and the helm-prereqs `flow.enabled` value were removed, phase 7h has no skip flag of its own and runs whenever REST is installed (only `--skip-rest` skips it, together with all of REST), and the Flow chart moved from `helm/charts/nico-flow` to `helm/nico-flow`. A leftover `nico-flow.enabled` key in umbrella values is ignored, because the umbrella no longer deploys Flow; `setup.sh` installs it. Sites running an external PostgreSQL (`postgresql.enabled: false` in helm-prereqs values) must provision the flow database and the `flow.nico.nico-pg-cluster.credentials` Secret in the `flow` namespace before running `setup.sh`, or phase 7h fails after its 120s credential wait.

### 2.0 → 2.1: MetalLB CRD ownership migration

**Impact:** This upgrade path requires special handling that `setup.sh` performs automatically. If you skip MetalLB's phase in your upgrade (for example, by removing it from the helmfile run), your site config objects (`IPAddressPool`, `BGPPeer`, `BGPAdvertisement`) will be deleted.

**Root cause:** In NICo 2.0, MetalLB was deployed with `crds.enabled: true` (the Helm chart default), which places all seven MetalLB CRDs inside the Helm release manifest. In NICo 2.1, `crds.enabled: false` is set explicitly so that the MetalLB cert rotator can take SSA field ownership of the CRD `caBundle` without conflicting with Helm on every re-sync. When Helm sees `crds.enabled` change from `true` to `false`, it removes the CRDs from its manifest — and Kubernetes garbage-collects every `IPAddressPool`, `BGPPeer`, and `BGPAdvertisement` instance stored as CRD resources, permanently deleting your site config.

**How setup.sh handles this:** Before running `helmfile sync` for MetalLB, `setup.sh` strips the `app.kubernetes.io/managed-by: Helm` label and the `meta.helm.sh/release-name` / `meta.helm.sh/release-namespace` annotations from any existing MetalLB CRDs. With the labels removed, Helm does not consider the CRDs part of its managed set and does not delete them during the sync. CRDs are then applied directly (server-side, `--force-conflicts`) before and after the helmfile sync.

**If you are upgrading manually** (not using `setup.sh`), you must strip Helm ownership from all MetalLB CRDs before running `helmfile sync` or `helm upgrade`:

```bash
for crd in $(kubectl get crd -o name | grep '\.metallb\.io$'); do
    kubectl annotate "${crd}" meta.helm.sh/release-name- meta.helm.sh/release-namespace- --overwrite
    kubectl label  "${crd}" app.kubernetes.io/managed-by- --overwrite
done
```

Then apply the CRDs directly before sync:

```bash
METALLB_VERSION="0.14.5"   # match the version in helmfile.yaml
helm template metallb metallb/metallb --version "${METALLB_VERSION}" \
    -n metallb-system --include-crds \
    | awk '/^---[[:space:]]*$/ { if (doc ~ /kind: CustomResourceDefinition/) printf "%s---\n", doc; doc = ""; next } { doc = doc $0 "\n" } END { if (doc ~ /kind: CustomResourceDefinition/) printf "%s", doc }' \
    | kubectl apply --server-side --force-conflicts -f -
```

### 2.0 → 2.1: DPF version update

The `helm-prereqs/doca-platform` submodule pin is updated with each NICo minor release to the tested DOCA Platform Framework version. On a 2.0→2.1 upgrade, DPF is upgraded from its 2.0 version to the 2.1 version automatically as part of phase 5b.

DPF manages DPU provisioning state in `DPUCluster`, `DPUService`, and `DPF` CRs, all of which persist across the upgrade. In-flight DPU provisioning workflows may pause while the DPF operator restarts; they resume automatically when the new operator pod comes up.

### 2.0 → 2.1: NICo Core startupProbe

NICo 2.1 requires `startupProbe` to be explicitly configured in the machine-a-tron deployment (issue #4298). The chart now validates this at render time and fails with a clear error if `startupProbe` is absent.

### 2.1 → 2.2: NICo REST postgres volume size

NICo 2.2 raises the `postgres` StatefulSet's `volumeClaimTemplates` storage request from 1Gi to 10Gi. Kubernetes forbids changing that field on an existing StatefulSet, so phase 7c of `setup.sh` deletes the StatefulSet with `--cascade=orphan` and re-applies it; the `postgres-0` pod and its `postgres-data-postgres-0` PVC are kept. The PVC of an upgraded site stays at 1Gi. It can be left as is, or grown in place if the StorageClass has `allowVolumeExpansion: true` and its storage provisioner supports expansion:

```bash
kubectl patch pvc postgres-data-postgres-0 -n postgres \
    -p '{"spec":{"resources":{"requests":{"storage":"10Gi"}}}}'
```

### 2.2 → 2.3: Machine-a-Tron startupProbe Default

NICo 2.3 raises the default `startupProbe.failureThreshold` from 20 to 120 (60 minutes), sized for a 250-rack site spread over ten pods ([issue 5968](https://github.com/dsx-ai-factory/infra-controller/issues/5968)). The threshold applies to each pod on its own, so size it for the pod that registers the most records. For larger sites, raise `startupProbe.failureThreshold` following the sizing rule in the chart's `values.yaml`, as `helm-prereqs/values/machine-a-tron-scale.yaml` does.

### 2.2 → 2.3: Vault Probe Settings

NICo 2.3 raises the Vault server probe `timeoutSeconds` from 3 to 10 and `failureThreshold` from 2 to 5 in `helm-prereqs/operators/values/vault.yaml`.

For example, on a 250-rack site, the active node missed two 3-second liveness probes under load, was killed, came back sealed, and the standby nodes stayed leaderless.

The Vault StatefulSet uses `updateStrategy: OnDelete`. This means that `helmfile sync` updates the pod template, but running pods keep the old probes until they are deleted. Phase 3 prints a warning naming the pods still running the previous revision. If the StatefulSet status cannot be read or has not caught up, the warning indicates that the revision could not be verified.

After the upgrade finishes, find the active node, then roll the pods one at a time, standby nodes first, and the active node last. The active node is the pod whose `HA Mode` is `active`:

```bash
for pod in vault-0 vault-1 vault-2; do
    echo -n "${pod}: "; kubectl exec -n vault "${pod}" -c vault -- vault status -tls-skip-verify | grep 'HA Mode'
done
```

From the repository root, run the following commands for each standby in turn, and only then for the active node. Replace `<pod>` with the pod being rolled and `<active>` with the pod whose `HA Mode` is `active` at that point. A recreated pod starts sealed and is not Ready until it is unsealed, so the first wait is for `Running`:

```bash
kubectl delete pod -n vault <pod>
kubectl wait pod/<pod> -n vault --for=jsonpath='{.status.phase}'=Running --timeout=300s
helm-prereqs/unseal_vault.sh
kubectl wait pod/<pod> -n vault --for=condition=Ready --timeout=300s
kubectl -n vault get secret vaultroottoken -o jsonpath='{.data.token}' | base64 -d \
    | kubectl exec -i -n vault <active> -c vault -- \
        sh -c 'VAULT_TOKEN=$(cat) vault operator raft autopilot state -tls-skip-verify' \
    | sed '/^Servers:/,$d'
```

The root token travels on standard input; it does not appear in the `kubectl exec` arguments that the API server records in audit events. The `sed` operation trims the output to the cluster summary: `Healthy`, `Failure Tolerance`, `Leader`, and `Voters`.

`unseal_vault.sh` returns once `vault status` reports the pod unsealed. Unsealing only opens the pod's own storage, and does not show that the pod has rejoined the cluster as a healthy voter. Continue to the next pod only when `Healthy` is `true`, `Failure Tolerance` is `1` on a three-node cluster, and `<pod>` is listed under `Voters`.

Right after the unseal, the summary can still show `Healthy` `false` and `Failure Tolerance` `0` until the leader hears from the pod. Rerun the check after a few seconds. A pod that comes back without its Raft data joins as a non-voter and appears under `Voters` only after autopilot promotes it. Deleting the next standby before the promotion can leave the three-node cluster below quorum. When the former active node is rolled, a standby has taken over; run the status loop again to find `<active>`.

If `kubectl wait` reports the pod as not found, the StatefulSet has not recreated it yet. Run the wait again.

### 2.2 → 2.3: Kustomize deployment deprecated

The Kustomize deployment under `deploy/` (`deploy/kustomization.yaml`,
`deploy/nico-base`, `deploy/nico-system`, `deploy/nico-unbound-base`) is
deprecated in 2.3 and will be removed in 2.4. Every service it deploys has a
Helm chart under `helm/`, and `setup.sh` installs NICo Core from those charts
only. Kustomize deployments keep working in 2.3 but receive no new
configuration. Before upgrading to 2.4, install with the Helm charts as
described in the [quick start](../getting-started/quick-start.md) and retire the
Kustomize overlays. The `rest-api/deploy/kustomize` bases that `setup.sh` uses
for cert-manager, PostgreSQL, and Temporal are not affected.

### 2.3 → 2.4: Kustomize deployment removed

The Kustomize deployment under `deploy/` is removed in 2.4. Install and
upgrade NICo Core with the Helm charts under `helm/`, either through
`setup.sh` as described in the [quick start](../getting-started/quick-start.md)
or directly as described in [`helm/README.md`](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md). Sites
still running the Kustomize manifests must move to the Helm charts before
upgrading to 2.4. The annotated site configuration example now lives at
[`helm/examples/nico-api-site-config.toml`](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/examples/nico-api-site-config.toml),
and the `.nico` service endpoint reference moved to
[DNS Service Endpoints](../configuration/dns-service-endpoints.md). The
`rest-api/deploy/kustomize` bases that `setup.sh` uses are not affected.

## Rollback

<Warning>
Downgrades are **not a supported version move**. The [release policy](../../RELEASE.md#upgrade-and-downgrade-support) tests forward upgrades only, and the supported recovery for a bad release is a forward-fix in the next patch. Treat the following procedure as disaster recovery for a failed upgrade, not as a routine operation.
</Warning>

`setup.sh` does not have a built-in rollback mechanism. Rollback consists of:

1. Checking out the prior release branch or tag.
1. Re-running `setup.sh` with the prior image tags.

For NICo Core and REST, the Helm release is rolled back in-place, and the database migration Jobs for the prior version run on startup. NICo's database migrations are designed to be forward-compatible; rolling back does not guarantee schema compatibility if the new version added non-nullable columns. This is why a pre-upgrade database backup is essential.

If the upgrade included the Kea cutover, follow the [Kea rollback procedure](../provisioning/kea-lts-upgrade.md#verify-service-and-rehearse-rollback) **before restoring the Core database**. Keep DHCP traffic fenced across the redeployment. Save the lease files separately and take a final Core backup after quiescing address writers. Proceed with the restore only if the site can recover the post-cutover assignments and reservations. Keep other address writers quiesced until the saved ownership matches the restored Core records and the lease stores are ready. Then resume DHCP service.

The database dumps from the [pre-upgrade checklist](#back-up-the-databases) are the rollback foundation: `nico-pg-cluster` holds `nico_system_nico` (NICo Core), `nico_rest` (NICo REST), `flow`, and any retained `psm` or `nsm` databases from a predecessor bundled-manager deployment. The `temporal`, `temporal_visibility`, and `keycloak` databases are there too, unless the Site still runs the standalone `postgres` StatefulSet. Restoring means replaying the SQL against a clean instance (`psql -f <dump>.sql`).

Re-running `setup.sh` with the prior image tags alone is **not** a complete rollback if the new version's migrations already ran. Restore the database dumps first, then deploy the prior version.

If you have upgraded to
[asynchronous peering deletion](#upgrades-that-introduce-asynchronous-peering-deletion),
do not return to an API that lacks it, even after restoring the database. Fix
the newer version instead.

For DPF, rolling back to a prior DPF version is not supported by NVIDIA. If DPF fails to upgrade, reach out to NVIDIA support rather than attempting a downgrade.

## Using setup.sh for individual component upgrades

You can narrow an upgrade to particular components with the `--skip-*` flags. `--skip-core` and `--skip-rest` skip exactly the phase they name - **none of them skip the prerequisite stack**, and there is no `--skip-prereqs`. NICo Flow (Phase 7h) has no skip flag of its own; it upgrades together with REST and is skipped only by `--skip-rest`. (`--skip-dpf` and `--skip-vault` are the exceptions: refer to their caveats in the flag table above. `--skip-core` also suppresses the `imagepullsecret` upsert that the Core migration Job uses.)

```bash
# Prerequisites + NICo Core; leave the REST stack untouched (skips Phase 7)
./setup.sh -y --skip-rest

# Prerequisites + NICo REST; leave Core untouched (skips Phase 6)
./setup.sh -y --skip-core

# Prerequisites only, fully non-interactive
./setup.sh -y --skip-core --skip-rest
```

The prerequisite phases therefore run on every invocation. That is by design and is cheap: each one is idempotent, and a phase whose inputs have not changed reconciles to the same state and exits quickly.

### Core-only Helm upgrade

To upgrade only the NICo Core release without running the prerequisite phases, use a chart and Core image built from the same repository revision, following the [image compatibility policy](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#image-configuration). Update both together when moving to a new revision. Ensure the namespaces for enabled API and PXE aliases exist before running Helm. See [Legacy alias namespaces](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#legacy-alias-namespaces).

Set `CORE_VALUES` to your site's complete Core values file and verify the effective DPF setting in the [pre-upgrade checklist](#review-values-file-changes). Run from the **repository root**:

```bash
helm upgrade --install nico ./helm \
    -n nico-system \
    -f "${CORE_VALUES:?Set CORE_VALUES to the site values file}" \
    --set-string global.image.repository="${NICO_IMAGE_REGISTRY}/${NICO_CORE_IMAGE_NAME:-nico}" \
    --set-string global.image.tag="${NICO_CORE_IMAGE_TAG}" \
    --timeout 600s --wait
```

<Warning>
This skips the MetalLB CRD handling, DPF management, the `imagepullsecret` upsert the migration Job depends on, and the other prereq phases. Only do this when you are certain those components do not need updating.

On a site without DPF, set `[dpf].enabled = false` in the effective Core TOML.

For a separately managed DPF installation, preserve `[dpf].enabled = true`,
the existing credential source settings and mounts, and
`nico-api.dpf.rbacCreate=true` when the Core chart manages the DPF RBAC.
This Helm upgrade leaves the installed DPF operator release in place.
The `setup.sh -y --skip-rest` reference workflow still runs phase 5b and
applies its pinned DPF chart and operator image.
</Warning>
