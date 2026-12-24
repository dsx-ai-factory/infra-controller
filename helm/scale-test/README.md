# scale-test

Runs the NICo scale-test acceptance suites as `helm test` Jobs against the
cluster the release is installed in, and, when `runner.enabled`, the fleet-up
runner as a plain Job. Each enabled suite runs one precompiled test binary from
the image under a namespace-scoped ServiceAccount.

## Install and run

```sh
helm install run ./helm/scale-test --namespace <ns> --create-namespace \
  --set image.repository=<registry>/scale-test-acceptance \
  --set image.digest=sha256:<digest>
helm test run --namespace <ns> --timeout 15m
```

`helm test --timeout` applies per hook operation and defaults to 5m, below the
600s (`testBudget.activeDeadlineSeconds`) Job deadline, so set it above the Job
deadline (for example `--timeout 15m`) to let each suite reach its own bound.

The `cluster` suite proves the Lease adapter against the real API server using
the pod ServiceAccount and needs only the chart's Role. The `lock` suite proves
the Lease site lock the same way and is off by default. The `probe` suite is off
by default too and needs `probeUrl` set to a reachable probe Service. The
`inventory` suite is off by default; when enabled it reads MAT Pods and
Services in `inventory.namespace`, mounts the referenced
`inventory.clientSecret`, and compares the served cohort to
`inventory.expected`. The `result` suite is off by default; when enabled it
proves the result ConfigMap claim, the compare-and-swap status write and the
authoritative result.json against the real API server and a mounted directory.

The `journal` suite is off by default and proves the run journal survives on a
volume. When enabled it creates one ReadWriteOnce run-data claim and renders two
chart-weighted `helm test` Jobs: a writer that writes a journal through the real
journal package with fsync, and a verifier that mounts the same claim read-only
and fails unless the journal reads back whole and matches this run. Both Jobs
are bound to `journal.runId`; set a fresh value per run so an older proof left
on the volume cannot pass. The run ID is a nonempty filename component: no `/`,
neither `.` nor `..`, and at most 128 bytes (for example `build-123`, not
`build/123`). `persistence.storageClass` is required whenever the claim is
created, and `persistence.create` creates the shared claim on its own for a
later run-results suite to reuse.

Unlike the other suites, the journal proof is not a `suites.<name>` entry.
Enable it with `journal.enabled=true`, a storage class and a fresh run ID.
Setting `suites.journal.enabled=true` is rejected with a message that points
here.

```sh
helm install run ./helm/scale-test --namespace <ns> --create-namespace \
  --set image.repository=<registry>/scale-test-acceptance \
  --set image.digest=sha256:<digest> \
  --set journal.enabled=true \
  --set persistence.storageClass=<class> \
  --set-string journal.runId=<fresh-id>
helm test run --namespace <ns> --timeout 15m
```

Re-running the journal proof against the same release needs a fresh
`journal.runId`, because `helm test` cannot change the installed value and the
writer refuses a run ID whose journal already exists. Rotate it with a valid
`helm upgrade` before the next `helm test`:

```sh
helm upgrade run ./helm/scale-test --namespace <ns> --reuse-values \
  --set-string journal.runId=<fresh-id>
helm test run --namespace <ns> --timeout 15m
```

The `fleetup` suite is off by default; when enabled it runs every fleet-up
readiness check (probe, empty site, metrics store, MAT inventory, nico-api
identity, control-plane pods and BMCs) against the live site with the
`inventory`, `store`, `probeUrl` and `runner.controlPlane` values, and needs a
go verdict, which only an empty site can give. Its nico-api identity values
`inventory.spiffe.trustDomain`, `serviceBasePaths`, `machineBasePath` and
`serverName` must all be set, or the suite fails before any check runs.

## Fleet-up runner

With `runner.enabled`, the release renders one Job, `runner-<runId>`, that
runs `/scale-test fleet-up` with a config.yaml rendered from values; no
acceptance suite need be enabled. It needs `runner.runId`, `probeUrl`,
`inventory.clientSecret`, `inventory.spiffe.trustDomain` and
`inventory.spiffe.serviceBasePaths` (the nico-api identity the runner checks;
an empty one fails the render). `trustDomain` must be the trust domain of the
client certificate's SPIFFE ID, and `serviceBasePaths` must list the base
path under which that ID names the `machine-a-tron` service, matching
nico-api's own SPIFFE settings, or the identity check fails and the run is
notReady. `inventory.spiffe.serverName` is optional: left empty, TLS checks
nico-api's certificate against the host in the nico-api URL the MAT pods
serve; set it to a name on the certificate when the two differ, or the
version call fails and the run is notReady. It also needs
`inventory.expected.release`, every
`inventory.expected` count (an explicit 0 where a type is absent),
`runner.controlPlane` and, while `runner.checkStore` is on, `store.url`. With
`runner.checkStore` off the run is diagnostic and never go.
The journal and the authoritative result go on the shared run-data claim
(`persistence`, which then needs `persistence.storageClass`), kept on
uninstall; a new `runId` is a new run. The result is
`<persistence.mountPath>/<runId>.result.json`, and its `detail` holds the full
readiness findings. The `<runId>-result` ConfigMap holds a short status: the
verdict, the failure reasons and a reference to that file. The chart adds
keep only while `runner.enabled` is true. If an upgrade disables the runner
but `journal.enabled` or `persistence.create` keeps the claim rendered, it
removes keep and a later uninstall deletes the claim. If neither keeps the
claim rendered, Helm 3 retains the existing annotated claim as an orphan
instead. Reinstall with the same release name to reuse the kept
claim. Helm refuses to adopt it under a different release by default. Deleting the
claim can delete the journal and result.json, depending on the volume's
reclaim policy, so preserve required data first. The Job deadline must exceed
`runner.wholeRunSeconds` plus the run's 90 s shutdown budget.

The stage window is `runner.wholeRunSeconds - runner.finalizeSeconds`;
readiness, writes and stages must fit. Ingestion finalize (min 1800 s)
collects ten summaries and end reads. Defaults leave 4800 s + 1800 s;
increase wholeRunSeconds and activeDeadlineSeconds for a longer window.
Increasing finalizeSeconds alone shortens the stage window.

`runner.resultMaxBytes`: 8 MiB default, 262144–16777216 bytes. Admission
reports bytes needed and keeps every unresolved key. Default headroom is
over 2× at 1,100 racks (18 hosts/rack, 2 DPUs/host), including UUID rack
IDs. The ceiling bounds the file; ConfigMaps hold only a small status.

`runner.bmc` sets port/concurrency/timeoutSeconds/tries (443/64/5/2). At
1,100 racks only 59,400 host/DPU BMCs are dialled: 929 batches at 64
workers, ~929 s at 1 s/reply or ~9,290 s for two 5 s tries each. Budget
readinessSeconds for measured BMC and list latency, below
finalizeSeconds. Raise concurrency only with measured site headroom.

`runner.probeRequestTimeoutSeconds`: 5 s default (1–600). Caller
deadlines, snapshot retention and freshness bound a 40-page DPU read.

Service lists allow 200,000 objects / 4,000 s: over 2× 88,000 Services /
176 pages at 10 s/page. The caller's readiness deadline may shorten
this; size it from measured list and BMC latency.

The 1.5 GiB journal cap is over 2× 40,700 writes using 30 attempts each.
The 4 GiB default claim holds over 2× that cap plus the result and its
atomic replacement. Check existing capacity and expansion support before
upgrading; retained files also consume space.

Install the runner into the MAT namespace: the release namespace must be the
one that holds the MAT Pods and Services, because the runner reads them in its
own namespace (not `inventory.namespace`) and keeps the site lock and the
result ConfigMap there. A later change could add a read Role in the MAT
namespace so the runner can be installed elsewhere.

The acceptance image is amd64-only, so the Jobs pin to amd64 nodes via
`nodeSelector` (`kubernetes.io/arch: amd64`); override it in values to schedule
elsewhere once a multi-arch image exists.

### Ingestion growth

`runner.growth.newPods` lists the MAT pods that an `ingestion` run adds to an
ingested site. Each entry is the pod's `nvidia-infra-controller/pod-name` label
and must match exactly one MAT pod. The other MAT pods are the existing fleet.
Leave the list empty for an empty site.

With `newPods` set, the runner skips the empty-site check. Before any write it
reads every stage from the probe. The existing fleet must be done in every
stage, each stage count must equal the fleet's own count, and the site must hold
no unit the fleet does not serve and no record of a new pod. The write plan then
holds only the new pods' records. `inventory.expected` still counts the whole
site. The result `detail.growth` lists the existing counts and each stage's
base count.

The runner accepts `newPods` only with `runner.dryRun: true`. Real growth runs
are tracked in
[#9775](https://github.com/dsx-ai-factory/infra-controller/issues/9775).

## Suites and RBAC

- Suites are selected under `suites.<name>.enabled`, ordered by `weight`.
  Required fixtures fail (never skip) when their inputs are missing.
- The Role grants Lease `get`/`create`/`update`/`delete` in the release
  namespace only. The `inventory` suite adds a namespace-scoped Role/Binding for
  Pod/Service `get`/`list` in `inventory.namespace` only; no ClusterRole, no
  Secret read. The `result` suite adds ConfigMap
  `get`/`create`/`update`/`delete` in the release namespace only (delete is for
  fixture cleanup; the production run never removes a result ConfigMap). The
  `fleetup` suite uses the `inventory` read Role. Later suites extend the chart
  at their first real use.
- The runner has its own ServiceAccount and Role in the release namespace:
  Lease and ConfigMap `get`/`create`/`update` (no `delete`) and Pod/Service
  `get`/`list`. No ClusterRole, no Secret read, never a kubeconfig.
- Each `runner.controlPlane` namespace gets a Role with Pod `get`/`list` only,
  bound to the runner's account and, when the `fleetup` suite is on, the test
  account.
- Jobs never restart, have `backoffLimit: 0`, bounded Job and test deadlines,
  run nonroot with a read-only root filesystem, all capabilities dropped and
  the RuntimeDefault seccomp profile.

## Instance creation, deletion and lifecycle

Install one runner Job with `instance-create`, `instance-delete` or
`instance-lifecycle`, a fresh `runner.runId` and explicit `runner.dryRun`.
Use the retained PVC across commands. Delete requires the latest successful
run's `.owned.json` basename and the same tenant, type and REST origin.
`instance.deleteCount` selects that many Ready owned instances by burst then name.
Zero or unset deletes all owned instances. The latest phase's `ownedManifest`
points to the remaining instances, including an empty manifest after release.
Already deleted hosts lose only their owned label. Retained and non-owned
instances stay outside the mutation cohort. Counts above Ready supply fail.

Lifecycle runs create and delete under one Lease and journal, retaining
pending work between phases. One result contains separate create/delete
stages and burst timings. Failed or unsettled create stops before delete.
Phase artifact names are distinct and retain the root journal identity.
Fixture teardown runs only after the final owned instance is released and
`fixture.teardown` is true. It still requires an empty tenant.

Set `runner.rest.org` to the tenant org and `providerOrg` to the provider org.
With `tokenSecret`, the runner rereads the mounted token but does not mint tokens.
Refresh `token` externally each half lifetime, before expiry, with both org grants.
A 401 stops as a clean refusal. Create mounts `ipxeSecret` key `script.ipxe`.
Pin an iPXE fixture suitable for the simulator. Phone-home is disabled.
For a private REST CA, set `runner.rest.caSecret.name` and `.key` (default
`ca.crt`). The client trusts only the supplied PEM bundle, capped at 1 MiB.
Without a CA Secret it uses system trust. HTTPS verification stays enabled.

Match `runner.observation.intervalSeconds` to the probe sweep interval.
A mismatch fails before writes and reports both values. Allow two
calibration sweeps in readiness. Supply every fleet count, every relevant
control-plane selector, and `apiPoolSelector` plus `apiPoolReplicas` covering
all API pool series. Start with a dry run, then five hosts.
Use `runner.instance.topologyOptimized: false` (default) across domains.

An unclear Machine label write is read back through the probe.
`runner.observation.labelReadbackSeconds` defaults to 1800 seconds, covering
two 10-minute inventory cycles plus probe headroom, within the work deadline.
The exact owned value settles addition, absence settles removal, and another
owner stops the run. Proven absence permits one journaled resend and another
read-back only when both fit the remaining budget. Unclear create/delete
mutations remain blocked for operator reconciliation.

Unsettled writes leave pending work and block the site Lease.
There is no automatic create/delete replay, cleanup or takeover.
Before recovery writes,
fence the old execution, inspect the journal and hashed sidecars, establish
a renewing maintenance Lease and validate ownership. Verify settlement in
native and REST state through the probe. Empty read-back after a lost create
is insufficient. Exercise this operator handoff before qualifying writes.
If the procedure is unavailable, keep the site blocked.

For one-install setup, configure `runner.fixture` and `runner.rest.auth` in
values.yaml alongside the inventory, shared probe/store, PVC and health
selectors. Provider and tenant Secrets use `client-id` and `client-secret`.
Keep clients, copied secrets and grants stable through teardown; Secrets copy once.
Provision provider and tenant identities and grants once at site bring-up.
Both client Secrets are required for fixture runs. Token URLs require HTTPS.
The optional REST CA covers token requests too. Credentials stay outside
the journal.

Supply a pinned simulator iPXE script and probe image. Attest loaded site
fabric coverage through `fabricPrefixCIDRs`.
A covering provider block is borrowed; REST chooses the child allocation
address. The run-owned REST sidecar requires native-sidecar support and
does not read rack/tray totals. Setup
freezes hosts across two sweeps before mutations and calibrates again after
setup. Budget Helm and runner deadlines for setup plus both calibrations.
Use one `helm install ... -f values.yaml --wait --wait-for-jobs --timeout ...`.

Start with `dryRun: true`, then a new run ID and `dryRun: false`. For delete,
keep the fixture settings/PVC, use `command: instance-delete` and set
`instance.ownedManifest` to the create run's owned manifest. Optional
`fixture.teardown` releases only proven-owned resources. Borrowed resources
and the tenant row remain. REST has no tenant delete route. Uncertain writes
require operator reconciliation under the live Lease. Uninstall never
releases fixtures.

For example, save the inventory, store, pod selectors and retained PVC values
above in `site-values.yaml`, then save this overlay as `instance-values.yaml`.
Replace placeholders and the iPXE script with the qualified fixture inputs.
The budget covers both lifecycle phases and repeated two-sweep gates at the
480-second cadence. Shorter budgets must account for the chosen burst count.

```yaml
runner:
  enabled: true
  dryRun: false
  wholeRunSeconds: 28800
  activeDeadlineSeconds: 28920
  readinessSeconds: 1800
  rest:
    url: https://rest.example
    org: scale-tenant
    providerOrg: provider
    caSecret: {name: rest-ca, key: ca.crt}
    auth:
      tokenUrl: https://identity.example/token
      providerSecret: provider-client
      tenantSecret: tenant-client
      tenantClientId: scale-tenant-client
  observation: {intervalSeconds: 480}
  instance: {"n": 5, burstSize: 5}
  fixture:
    name: scale-fixture
    siteId: "<site UUID>"
    machineCapabilities: [{type: GPU, name: "<capability name>", count: 4}]
    ipBlockCIDR: 10.210.0.0/16
    allocationPrefixLength: 18
    subnetPrefixLength: 18
    fabricPrefixCIDRs: [10.210.0.0/16]
    ipxeScript: "#!ipxe\n<pinned simulator boot commands>\n"
    probeImage: "<probe repository>@sha256:<digest>"
```

Create five instances, then wait for the Job to finish before upgrading
the same release to delete two. Keep the namespace, release name and
run-data claim across commands, and use a fresh runId for each Job:

```bash
helm install instance-test helm/scale-test --namespace <ns> \
  -f site-values.yaml -f instance-values.yaml \
  --set runner.command=instance-create --set runner.runId=create-five
helm upgrade instance-test helm/scale-test --namespace <ns> \
  -f site-values.yaml -f instance-values.yaml \
  --set runner.command=instance-delete --set runner.runId=delete-two \
  --set runner.instance.deleteCount=2 \
  --set runner.instance.ownedManifest=create-five.owned.json
```

Continue from `delete-two.owned.json` for the remaining three. Teardown is
optional and waits until none remain. Run the complete six-instance
lifecycle after earlier runs have released the tenant:

```bash
helm upgrade instance-test helm/scale-test --namespace <ns> \
  -f site-values.yaml -f instance-values.yaml \
  --set runner.command=instance-lifecycle --set runner.runId=lifecycle-six \
  --set runner.instance.n=6 --set runner.instance.burstSize=2 \
  --set runner.fixture.teardown=true
```

### Firmware wave

Firmware needs the new Core window contract and probe firmware/config reader.
Provision automatic update policy and an admin-CLI client Secret before the
run. Core must map that certificate to ExternalUser through its configured
issuer mapping. MAT and Flow service certificates do not grant catalog writes.
The runner sets the selected catalog target and never restores it, including
after failure. Cleanup closes owned windows only. Keep other catalog, policy
and allocation writers idle during the command.

The run replaces stored ordering for this vendor/model with enum order
(BMC before UEFI). Operators needing another order must set it again
after the run.
A definite InvalidArgument permits one selected-only ordering fallback.
If that is also rejected, set the runtime ordering manually.

Each run adds or updates its component's runtime target, keeping others.
Eligibility requires every other configured component to be current.
Run one component series at a time: all BMC waves, then UEFI waves on
BMC-current hosts. An operator may clear a model's runtime row only
when that model has no static firmware targets.

Set probe and observation intervals to at least the longest sweep / 0.75.
Core's FailedFirmwareUpgrade ends the run Failed even if Core retries.
Cleanup stays NotClean while that host is not Ready.

Firmware also uses `runner.instance.apiPoolSelector` and `apiPoolReplicas`.

Firmware runs independently of instance tests, even while instances exist.
Only free eligible hosts enter its cohort. It uses its own run-data claim.
Use a fresh firmware runId and replace the capitalized placeholders.
Set cleanupSeconds to at least
`60*batches + (batches+1)/2 + 5*intervalSeconds + 2*poll + 60`, where
`batches = (N+99)/100`, using integer arithmetic and probe poll seconds.
The poll must be shorter than twice the observation interval.
The common `site-values.yaml` supplies the image, probe/store URLs,
inventory counts/release, SPIFFE settings, control-plane
selectors and API-pool selector/replicas. Do not layer instance-values.yaml
or enable its sidecar. Observation must match both probe reader intervals. Set
`runner.firmware.managerScrapeSeconds` to the nico-api metric scrape interval.

```yaml
# Firmware overlay: firmware-values.yaml
inventory:
  clientSecret: ADMIN_CLI_SECRET
runner:
  enabled: true
  command: firmware
  runId: fw-dry
  dryRun: true
  lockName: SITE_LOCK_NAME
  wholeRunSeconds: 14400
  activeDeadlineSeconds: 16000
  observation: {intervalSeconds: 120}
  firmware:
    'n': 5
    cleanupSeconds: 900
    component: bmc
    targetVersion: "TARGET_VERSION"
```

```bash
set -eo pipefail
helm install fw-dry ./helm/scale-test -f site-values.yaml \
  -f firmware-values.yaml --wait --wait-for-jobs --timeout=5h
kubectl get configmap fw-dry-result -o jsonpath='{.data.result\.json}' | \
  jq -se 'length == 1 and .[0].verdict == "passed"'
helm install fw-bmc ./helm/scale-test -f site-values.yaml \
  -f firmware-values.yaml --set runner.runId=fw-bmc --set runner.dryRun=false \
  --wait --wait-for-jobs --timeout=5h
kubectl get configmap fw-bmc-result -o jsonpath='{.data.result\.json}' | \
  jq -se 'length == 1 and .[0].verdict == "passed"'
helm install fw-uefi ./helm/scale-test -f site-values.yaml \
  -f firmware-values.yaml --set runner.runId=fw-uefi --set runner.dryRun=false \
  --set runner.firmware.component=uefi \
  --set-string runner.firmware.targetVersion=UEFI_TARGET_VERSION \
  --set-string runner.firmware.artifactURL=UEFI_ARTIFACT_URL \
  --set-string runner.firmware.artifactSHA256=UEFI_ARTIFACT_SHA256 \
  --wait --wait-for-jobs --timeout=5h
kubectl get configmap fw-uefi-result -o jsonpath='{.data.result\.json}' | \
  jq -se 'length == 1 and .[0].verdict == "passed"'
```

Run these commands in order and stop if Helm or the result check fails.
Read the authoritative result file before starting the next component series.

The artifact defaults are the public CPython v3.12.0 LICENSE file at
`https://raw.githubusercontent.com/python/cpython/v3.12.0/LICENSE`, SHA256
`3b2f81fe21d181c499c59a256c8e1968455d6689d269aa85373bfb6af41da3bf`.
These dummy bytes are MAT-only. For real hardware, set
`runner.firmware.artifactURL` and `artifactSHA256` to the trusted HTTPS image
and its digest. URLs must not contain credentials.

Configure the MAT site's Core policy before the run. This is site TOML, not
a runner value. The runner never changes policy or restarts Core:

```toml
max_concurrent_machine_updates = 100
machine_update_run_interval = 300
[firmware_global]
autoupdate = true
requires_manual_upgrade = false
```

Choose one live component per run. Structural preflight requires at least N
healthy, allocatable hosts with clean ownership evidence and closed windows.
After proving the catalog target, two-sweep admission requires N hosts with
coherent behind-target inventory and all other configured components current.
An admission shortage opens no windows and leaves the catalog target in place.
Catalog proof allows three reader intervals plus one poll. Preflight and
post-proof admission each use their own readiness budget within the run deadline.

Dry runs make no RPC mutations. They report the structural eligible count,
and whether a catalog write is needed.
They do not prove target application or measure upgrade timing. A live catalog
write is never replayed. If its outcome cannot be proven, no windows open.
Reconcile that catalog before a later run uses a different target.

Live runs attempt bounded closure of exact owned windows after a stop while
the Lease remains live. Unknown window commits or active requests retain
`needsCleanup` for operator reconciliation. A persistent catalog write alone
creates no window cleanup obligation; an unclear outcome remains in the
journal and result. A closed or expired window does not cancel work.
