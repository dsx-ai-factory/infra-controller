<!--
SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
SPDX-License-Identifier: Apache-2.0
-->

# nico-site-health-probe

Synthetic monitoring for a NICo site's APIs (issue #5360). A single-replica
Rust service (source: `crates/site-health-probe`) continuously runs read-only
probes against nico-api (gRPC over SPIFFE mTLS) and nico-rest-api (HTTPS with
a Keycloak service-account client) and exposes latency/outcome metrics for the
site's Prometheus to scrape.

The subchart ships with nico-machine-a-tron but is **disabled by default**:
it needs site-specific configuration (at minimum the image) before it can run
anywhere real, so an unconfigured install would only produce a pod stuck in
ImagePullBackOff. Enable it wherever the image is provided:

> ```yaml
> nico-site-health-probe:
>   enabled: true
>   image:
>     repository: <registry>/site-health-probe
>     tag: "<version>"
> ```
>
> The default `image.repository` (`site-health-probe`) deliberately has no
> registry prefix and will not resolve in real clusters — every deployment
> sets it.

## Probes

| Probe | API | Default | What it measures |
|---|---|---|---|
| `grpc_machines` | nico-api | on | `FindMachineIds` + a first-page `FindMachinesByIds` — the `machine show` read path including the PostgreSQL round-trip. Each run dials fresh, so the first operation includes TCP + TLS + HTTP/2 setup (the cold path a new client sees) and re-reads the mounted certs, making cert-manager rotation restart-free. |
| `rest_machines` | nico-rest-api | off | `GET /v2/org/<org>/nico/machine` with a client-credentials bearer token. |
| `rest_instances` | nico-rest-api | off | `GET /v2/org/<org>/nico/instance`, same auth. |

The REST probes stay off until the site provides their inputs: the org, the
Keycloak token URL, a service-account client and its secret (an existing
Secret), and the REST CA bundle (`restCa`) since nico-rest-api serves TLS from
its own issuer. REST targets and the token URL must be `https://` URLs — the
probe refuses plaintext endpoints (and refuses redirects) because the requests
carry credentials. Unlike the gRPC probe's SPIFFE material, which is re-read
on every run, the REST CA bundle is loaded once at startup: after rotating
`restCa`, restart the probe pod (runs fail with certificate errors until
then).

The gRPC probe authenticates as
`spiffe://<trustDomain>/<namespace>/sa/nico-site-health-probe`, where the
namespace segment defaults to the release namespace (nico-api accepts SPIFFE
identities under its own namespace; set `certificate.identityNamespace` when
nico-api runs elsewhere). nico-api's internal RBAC grants exactly this
service identity read-only access to `FindMachineIds`, `FindMachinesByIds`
`FindHostStatesByIds`, `GetDesiredFirmwareVersions` and `ListHostFirmware`.

## Metrics

Served on the `metrics.port` value (default `:9009`) at `/metrics`, with
`/health` (liveness) and `/ready` (readiness) beside it. The metric set is
documented here rather than in `docs/observability/core_metrics.md` because
that catalogue is generated from the Rust Event framework's integration tests,
which this standalone binary is not part of.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `carbide_site_health_probe_request_duration_milliseconds` | histogram | `api`, `probe`, `operation` | Duration of synthetic probe requests against NICo APIs, by API surface, probe, and operation. SDK default buckets (0 ms – 10 s). |
| `carbide_site_health_probe_requests_total` | counter | `api`, `probe`, `outcome` | Probe runs by outcome (`success`, `failure`, `timeout`). Timeout is separate from failure: a slow-but-alive API and a down API are different incidents. A call cut at the call timeout, or answered `DEADLINE_EXCEEDED`, counts as `timeout` too. |
| `carbide_site_health_probe_calls_total` | counter | `api`, `call`, `result` | Calls to each API (`nico-api`, `nico-rest-api`) by call and result: `ok`, `timeout` (cut at the call timeout, or answered `DEADLINE_EXCEEDED`), `pushback` (429, 503, `RESOURCE_EXHAUSTED`, `UNAVAILABLE`), `error` (any other failure) and `cancelled`. `cancelled` is a started call whose future was dropped before it returned, by the probe's own timeout or by shutdown. The server may still have finished it. A call still waiting for its turn at the API's gate is not counted. |
| `carbide_site_health_probe_up` | gauge | `api`, `probe` | 1 if the probe's most recent run succeeded, 0 on failure, timeout, or panic — the gauge operators alert on. |
| `carbide_site_health_probe_last_run_timestamp_seconds` | gauge | `api`, `probe` | Unix time of the most recent completed run; a stale value means the probe is wedged or stopped. |

Label values: `api` ∈ {`nico-api`, `nico-rest-api`}; `probe` ∈
{`grpc_machines`, `rest_machines`, `rest_instances`}; `operation` ∈
{`find_machine_ids`, `find_machines_by_ids`, `get_machine`, `get_instance`}.

Alert on metric absence as well as `up == 0`: a probe wedged on its very
first run has no series yet (the watchdog reports it after twice the probe's
timeout), so pair the `up` alert with `absent(...)` or a staleness check on
`last_run_timestamp_seconds`.

Set `serviceMonitor.enabled=true` to render a ServiceMonitor for
Prometheus-operator sites. Its `serviceMonitor.interval` defaults to
Prometheus's global interval, or 5s with state on, and with state on must be
at most half the fastest reader interval. Otherwise scrape the metrics
Service, named
`nico-site-health-probe-metrics` by default (the chart name plus `-metrics`,
independent of the Helm release name; with `nameOverride` set it is
`<nameOverride>-metrics`).

With state on and the ServiceMonitor enabled, `/v1/config` tells clients
where the probe's series are stored: a selector and the scrape interval. The
selector defaults to `job=<metrics Service>` and `namespace=<release
namespace>`, the labels the ServiceMonitor's scrape gives the series. Set
`state.metrics.selector` only when the store relabels them. For a scraper
other than the ServiceMonitor, set `state.metrics.scrapeInterval` (a quoted
Prometheus duration) and the selector its series carry; the chart refuses
one without the other. Label names starting with `__`, the probe's own
series labels (`type`, `family`, `state` and the rest) and blank values are
refused. The probe never reads the store itself.

## Site state readers and the /v1 API

With `state.enabled`, the probe also reads the site's state on a schedule
and serves it. Readers call nico-api and nico-rest-api read-only, GET only on
REST, through one gate per API: at most one call in flight, `state.caps`
calls per second, a deadline per call, and back-off on pushback (429, 503,
`RESOURCE_EXHAUSTED`, `UNAVAILABLE`). The latency probes share these gates.

| Reader | API | Default schedule | Reads |
|---|---|---|---|
| `devices` | nico-api | 120 s, 600 s timeout | Censuses and by-ID records of hosts, DPUs, switches, power shelves, racks and instances; expected records; open host firmware requests |
| `rest_inventory` | nico-rest-api | 120 s | Site totals (machine, rack, tray; `restInventory.totals: false` skips them) and a site check, as the provider |

The provider instance total is unavailable because the REST API has no
provider-scoped instance count. Other supported totals are collected
independently of that capability.

Firmware targets and update limits require the config reader
(`state.readers.nicoConfig`, below). With it disabled, their filters answer
422 `field_unavailable` and `/v1/config` serves them as `null`. Tenant
allocation and REST unit reads require the optional instance fixture below.

Each reader publishes one immutable snapshot per count family. A family is
replaced only by a complete sweep: a failed or unresolved read keeps its last
snapshot and sets `last_attempt_failed`. The pod turns ready once every
enabled reader has one complete sweep, and stays ready. The metrics Service
publishes the pod before then too, so Prometheus scrapes the sweeps that
come before readiness, failed ones included. A replaced snapshot stays
readable for `state.paging.keepSeconds` only when a `/v1/units` cursor
points into it; otherwise it is dropped at once, so a site nobody pages holds
one snapshot per family.

The state readers need a nico-api client certificate that maps to an external
user (`nicoApiClientCert.existingSecret`, keys `ca.crt`, `tls.crt`,
`tls.key`): the SPIFFE identity may call only `FindMachineIds`,
`FindMachinesByIds`, `FindHostStatesByIds`, `GetDesiredFirmwareVersions` and
`ListHostFirmware`. REST identities take client credentials, a bearer token
in a Secret, or a token file.

The nico-api reader runs by default once state is on; the REST reader stays
off until its inputs exist. Hosts are read with the compact host read
(`FindHostStatesByIds`) under the default `state.nicoApi.hostRead: auto`.
On a nico-api without it (`UNIMPLEMENTED`) the probe warns once ("falling
back to full host read", with the code) and reads `FindMachinesByIds` until it
restarts. `PERMISSION_DENIED`, which an older RBAC table answers for an
unknown method but a rolling upgrade or an identity problem answers too, warns
once and reads in full for 10 sweeps. The probe then tries the compact read
again, and goes back to it when nico-api answers. Check that warning and
`host_read_mode`, which shows which read the current host snapshot used.
A host snapshot is always one read: a fallback part way through a sweep reads
every host in full again. `full` and `compact` pin one read. Under `compact`
an unserved read fails the host family.

The compact read changes where `vendor`, `model` and the versions come from.
The full read takes them from the machine's DMI data and BMC record. The
compact read takes them from the BMC's explored report, and a host with no
report has none of them. `vendor` is nico-api's name of the maker under both
reads, such as `nvidia` or `lenovo`, and `null` for a maker DMI cannot name.
`model` is a label of the host metrics, so on a site that upgrades from
`full`, or that falls back, the series change names once. Pin `hostRead: full`
to keep the DMI values. An explored report may hold no UEFI version, so
`uefiVersion` can be `null` under the compact read: firmware checks read the
full firmware inventory, not these fields. `reportError` is the explored
report's error type only, such as `Unauthorized`, or `other`.

A complete REST-enabled state section:

```yaml
nico-site-health-probe:
  enabled: true
  nicoApiClientCert:
    existingSecret: nico-site-health-probe-admin   # ca.crt, tls.crt, tls.key
  restCa:
    existingSecret:
      name: nico-rest-ca
  state:
    enabled: true
    siteId: <REST site ID>
    rest:
      target: https://nico-rest-api.nico-rest.svc.cluster.local:8388
      provider:
        org: <provider org>
        auth:
          tokenUrl: https://<keycloak>/realms/<realm>/protocol/openid-connect/token
          clientId: <provider client>
          existingSecret:
            name: <provider client secret>
            key: client-secret
    readers:
      restInventory: {enabled: true, interval: 120s, timeout: 600s}
```

### API

Served on `api.port` (default 9010) by the `<name>-api` Service. Wire types:
`crates/site-health-probe-api`. Parameters are camelCase, times RFC 3339 UTC,
unknown parameters are 400. Errors carry
`{"error": {"code", "message", "field"}}`. 503 carries `Retry-After`.

| Method and path | Answers | Errors |
|---|---|---|
| `GET /v1/count` | Units matching a filter in the newest complete sweep, with its snapshot ID and sweep times | 400, 422 `unsupported_filter` and `field_unavailable`, 503 `no_complete_sweep` |
| `GET /v1/units` | Units with state, reason and type fields, 100 per page (max 1,000), cursor paging pinned to one snapshot | As count, 409 `snapshot_expired` |
| `POST /v1/units/query` | The same, with a JSON body that can ask for up to 10,000 IDs (`missingIds` lists absent ones) | As `/v1/units` |
| `GET /v1/config` | `restSite`: the REST site checked against the device census (`match`, `mismatch` or `unknown`; always `unknown` with the devices reader off), with its read times. With the devices reader enabled, a nonempty page with controller IDs waits for the first device census. Empty or ID-less pages publish `unknown`. `null` while the REST inventory reader is off, which is not a site match. `nicoApi` and `rest` are `null` until their readers return. `metrics`, with a declared scrape cadence: the metric contract version, the selector, the scrape interval, the interval of each family an enabled reader sweeps, and the process start time the probe publishes | 400, 503 while the REST inventory reader is on and waits for its first site check |

At shutdown, requests still running after 10 s are cut short with 503 and
their connections close.

Allocatability and update eligibility filters are 422 `field_unavailable`
while the current host snapshot was read without the compact host read, or
some host in it has no answer; exact version filters
(`bmcVersion`, `uefiVersion`) and the tenant's REST instances
(`type=instance&source=rest`) are 422 `field_unavailable` until the firmware
and instance tests; rack and tray totals are 422 on a site without NICo
Flow, and the instance total is always 422.

### State metrics

Names, labels and the filter rules behind `/v1/count` are declared in
`crates/site-health-probe-api/src/metrics.rs`, shared with clients that read
the series back.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `carbide_site_health_probe_units` | gauge | `type`, `stage`, `state` | Units per type and state; every unit counts under `registered`, ready and error units also under their stage |
| `carbide_site_health_probe_hosts` | gauge | `model`, `instance_type`, `state`, `allocatable`, `update_complete` | Hosts |
| `carbide_site_health_probe_hosts_update_eligible` | gauge | `model`, `eligible`, `reason` | Firmware update eligibility (`unknown` without the compact host read). `reason` is a nico-api code, or `other` for a code the probe does not know |
| `carbide_site_health_probe_host_firmware_requests` | gauge | `model`, `initiator` | Open host firmware requests |
| `carbide_site_health_probe_unresolved_units` | gauge | `type` | DPUs no host lists |
| `carbide_site_health_probe_expected_records` | gauge | `type`, `linked` | Expected records, linked when exactly one census device links to them |
| `carbide_site_health_probe_identity_mismatches` | gauge | `type`, `kind` | `ambiguous_link` records and devices with `no_expected_record` |
| `carbide_site_health_probe_rest_totals` | gauge | `resource` | REST site totals; absent while unavailable |
| `carbide_site_health_probe_rest_totals_available` | gauge | `resource` | 0 after the site answered 412, and always 0 for `instance` |
| `carbide_site_health_probe_rest_site_match` | gauge | `result` | Whether the REST site is this NICo site, one-hot |
| `carbide_site_health_probe_sweep_start_timestamp_seconds`, `sweep_complete_timestamp_seconds`, `sweep_duration_seconds` | gauge | `reader`, `family` | The sweep behind each family's current snapshot |
| `carbide_site_health_probe_last_attempt_failed` | gauge | `reader`, `family`, `kind` | Why the newest attempt failed (`none`, `timeout`, `pushback`, `rpc`, `unresolved`, `decode`), one-hot |
| `carbide_site_health_probe_process_start_timestamp_seconds` | gauge | none | Process start, tells restarts apart |
| `carbide_site_health_probe_host_read_mode` | gauge | `mode` | How the current host snapshot was read, `full` or `compact`, one-hot |
| `carbide_site_health_probe_host_predicates_known` | gauge | `predicate` | 1 when the current host snapshot has the predicate (`allocatable`, `updateEligible`) for every host, else 0. Their filters answer 422 while it is 0 |
| `carbide_site_health_probe_sweeps_total` | counter | `reader`, `family`, `result` | Sweeps that published (`complete`) or kept the last snapshot (`incomplete`) |
| `carbide_site_health_probe_unknown_states_total` | counter | `metric`, `type` | States outside the pinned tables |

A count and its sweep times in one scrape always come from the same sweep. A
label set gone from a newer snapshot is 0 for 15 minutes, then dropped. A
failed read never publishes 0.

### Site check runbook

Prepared for the first site run, not yet run. With the readers settled (two
device sweeps without change), compare `/v1/count` with the database, read
only:

```sql
SELECT count(*) FILTER (WHERE id LIKE 'fm100h%') AS hosts,
       count(*) FILTER (WHERE id LIKE 'fm100d%') AS dpus,
       count(*) FILTER (WHERE id LIKE 'fm100h%'
                        AND controller_state->>'state' = 'ready') AS ready_hosts
FROM machines;
SELECT count(*) FROM switches WHERE deleted IS NULL;
SELECT count(*) FROM power_shelves WHERE deleted IS NULL;
SELECT count(*) FROM racks WHERE deleted IS NULL;
SELECT count(*) FROM instances WHERE deleted IS NULL;
SELECT count(*) FROM expected_machines;
SELECT count(*) FROM expected_switches;
SELECT count(*) FROM expected_power_shelves;
SELECT count(*) FROM expected_racks;
```

Each must equal `/v1/count?type=<type>` (and `stage=ready` for ready hosts)
when no unit changed between the sweep's `readAt` and the query. Then check
Prometheus: an instant query of
`carbide_site_health_probe_sweep_complete_timestamp_seconds{family="host"}[5m]`
must return one sample per scrape interval, and record its dedup and
downsampling settings with the result.

## Certificate note

Like the machine-a-tron pod certs, the probe's TLS secret
(`nico-site-health-probe-tls`; with `nameOverride` set it is
`<nameOverride>-tls`) survives chart uninstalls. After a reinstall that
rotated the site CA, delete the stale secret so cert-manager reissues it:

```bash
kubectl delete secret nico-site-health-probe-tls -n <namespace>
```

### Instance fixture reads

Set `state.rest.tenant.org`, `tenantId`, `instanceType` and `auth` to enable
single-tenant instance evidence. Use the existing `auth` token-file or Secret
settings, with a tenant org distinct from the provider org. The provider
identity reads all site Machines, including labels. The tenant identity reads
its instances and quota. No caller identity is accepted in `/v1` requests.

`GET /v1/units?type=instance&source=rest` returns REST IDs, names, tenant UUIDs,
REST Machine IDs and status, plus `controllerInstanceId` for NICo agreement.
`GET /v1/units?type=host&source=rest` returns REST Machine IDs and state, with
`restMachine` containing `controllerId`, `instanceType`, `instanceId`,
`tenantId`, `labels` and the backend's `isUsableByTenant` flag. This flag comes
from the provider view, not proof of a tenant grant. Combine exact type/quota
and free REST state with NICo allocatability. Preserve labels on updates.
Both listings use existing immutable cursor paging and `/v1/units/query`.
REST count queries remain unsupported. Native instance counts are unchanged.

`GET /v1/config?instanceType=<id>` exposes `rest.tenantAllocation` for the
configured type, with a tenant UUID and the existing read/error timestamps.
The source is `tenant/current`, then `instance/type/<id>` with allocation
stats and provider ownership, so provider-wide quota cannot masquerade as
tenant quota. A different type returns no allocation. Before the first good
read, allocation is null. Failed reads retain the old value and its error.

Unit/count sweep metadata adds `lastAttemptSucceeded` and
`lastAttemptError`. Failed attempts do not refresh the retained snapshot's
source times. Before the first good unit read, 503 includes any recorded,
sanitized source failure. Require success, a matching process and bounded
source age.
A complete REST scan is bounded to 200,000 rows and 256 MiB across pages,
rejecting duplicate IDs, missing pages and changing totals. REST pages share
no transaction. Repeat full agreement after writes settle, and never infer
late-create settlement from an empty listing. The fixture adds two allocation
GETs plus Machine/instance pages to the shared API gate. Existing inventory
calls remain. Calibrate the complete reader workload before timing a run.

`state.readers.nicoConfig.enabled` opts into read-only NICo configuration
reads with `interval: 60s` and `timeout: 120s`. Pin an image supporting this
reader before enabling it. Disabled charts omit `nico_config` so older
probe images still parse their configuration. Config-only reads require
`nicoApiClientCert.existingSecret`, using the existing `state.nicoApi`
target, TLS and call caps. Deploy compatible NICo permissions first.

Firmware observation uses three bounded NICo configuration reads per sweep.
`/v1/config` exposes canonical targets, inventory regexes, nullable policy
settings and a content revision. A failed attempt retains the last successful
content and its original read times. Config filters require the reader.

Compact host units include nullable update windows, policy evidence and every
matched firmware inventory entry. `firmwareConfig` identifies the configuration
pinned before and after the host read. Missing, stale or changed configuration
keeps normal host data available with unknown firmware phases.

`carbide_site_health_probe_hosts_firmware{vendor,model,component,phase,ready}`
counts each host once for BMC and UEFI, with explicit zeros for observed
vendor/model pairs. Phase is
`unknown`, `behind`, `updating`, `failed` or `current`. Ready additionally requires
native Ready, done and allocatable. Versions and IDs never become labels.
The unlabeled `carbide_site_health_probe_firmware_config_revision` and
`carbide_site_health_probe_host_firmware_config_revision` gauges preserve
configuration provenance without creating revision label sets.

`/v1/count` and `/v1/units` accept `type=host`, exact `vendor` and `model`,
`firmwareComponent=bmc|uefi`, and optional `firmwarePhase`/`firmwareReady`.
Each completed source read stays fresh for twice its reader interval after
it finishes; the reader timeout bounds sweep duration.
Disabled config or full-only reads return 422. Missing, failed or stale source
evidence returns 503. Firmware phases describe observations, not authorization
to upgrade. Existing readers and commands work with the config reader disabled.
