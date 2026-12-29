# Rack Management Service (RMS) Backend <Badge intent="info">v2.2</Badge>

NICo delegates rack-level hardware operations to the **Rack Management Service (RMS)**, a
separate service that owns the protocols each device class speaks. NICo decides *what* should
happen to a rack and RMS carries it out against compute trays, NVSwitch trays, and power
shelves.

This page explains the shape of that integration: the service boundary, the deployed
components, the transports and trust between them, and the RMS APIs NICo depends on. For the
settings that turn the integration on, refer to
[RMS Configuration](../../configuration/rms.md).

## The Challenge

A single NVL rack presents several hardware management protocols at the same time. Compute
trays, power shelves, and NVSwitch tray BMCs speak Redfish. NVSwitch trays also speak NVUE
REST, the NVOS CLI over SSH, and image transfer over SFTP. A rack-wide firmware update has
ordering rules between component classes, device reboots, and partial-failure states. RMS
reports these as one outcome rather than as several dozen independent device calls.

Building that into NICo would put per-vendor hardware protocol handling inside the service
that also owns tenancy, provisioning, and network isolation. RMS exists so that boundary stays
clean: NICo keeps the site-level lifecycle, and one service behind a single gRPC API absorbs
the hardware protocol surface.

## How the Integration Works

### Service Boundary

| Concern | Owner |
| --- | --- |
| Rack, machine, and tenant lifecycle; inventory of record | NICo |
| Deciding when a rack enters maintenance and what to apply | NICo |
| Selecting the firmware manifest for a rack profile | NICo |
| Translating a request into Redfish, NVUE, SSH, SFTP, gRPC, and gNMI calls | RMS |
| Per-device ordering, retries, and job aggregation | RMS |
| Downloading firmware artifacts named by the manifest | RMS |

NICo builds an RMS client only when the site configuration supplies `[rms] api_url`. Without
it, NICo Core still starts, but an RMS-backed Component Manager cannot initialize. Its RPCs
return configuration errors.

### Deployed Components

![NICo and RMS deployment architecture, showing users, the NICo and RMS namespaces, shared platform services, and rack hardware, with the transport and authentication used on each connection](../../static/nico-rms-architecture.svg)

RMS runs as its own Deployment in its own namespace, alongside NICo rather than inside it:

- **`rms-api-server`** runs in the **`rack-manager`** namespace and is reached through a
  ClusterIP Service of the same name. Port `8801` serves the gRPC API and port `8802` serves
  Prometheus metrics at `/metrics`. The RMS chart's `ServiceMonitor` is disabled by the NICo
  site values and enabled by `setup.sh` only with `--with-observability`. Sites can instead
  configure an OpenTelemetry Collector to scrape the endpoint. When collectors run as a
  DaemonSet, shard the target so only one collector scrapes it and duplicate samples are not
  produced. The RMS API Deployment does not define Kubernetes liveness or readiness probes.
- **Replica count is one.** RMS does not yet share state between replicas, so a load-balanced
  deployment can return inconsistent results.
- **Runtime configuration** is a single TOML file the container reads at startup from
  `/etc/rms/config.toml`.
- **Persistence** uses a database and user separate from NICo's on the same PostgreSQL cluster,
  which keeps RMS migrations, permissions, and restore decisions independent of NICo's.
- **Certificates** are issued by cert-manager from the same certificate authority that signs
  NICo's own certificate, which is what lets the two services complete mutual TLS without
  extra configuration. The reference installation issues the RMS certificate from the
  `site-issuer` ClusterIssuer, with or without Vault.

### Transport and Trust

Credential-bearing connections crossing a trust boundary are authenticated. The mechanism
differs by hop:

| Connection | Transport | Authentication |
| --- | --- | --- |
| NICo Core to RMS | gRPC on port `8801` | Mutual TLS |
| RMS to compute tray BMC and HMC | Redfish over HTTPS | HTTP basic authentication |
| RMS to power shelf controller | Redfish over HTTPS | HTTP basic authentication |
| RMS to switch NVUE REST API | HTTPS on port `8765` | HTTP basic authentication and mutual TLS |
| RMS to switch NVOS CLI and image transfer | SSH and SFTP on port `22` | SSH credentials |
| RMS to switch NMX-C | gRPC and gNMI | Mutual TLS |
| RMS to firmware artifact host | HTTPS when sending an API key; HTTP permitted only for unauthenticated downloads | Optional artifact API key, set by the manifest |
| RMS to PostgreSQL | PostgreSQL over TCP on port `5432` | Password from a Kubernetes Secret, TLS required |

NICo does not need a dedicated RMS client certificate. The RMS client library discovers
NICo's own SPIFFE certificate mount and presents it to RMS, and because the RMS server
certificate is signed by the same certificate authority, both directions verify. Supplying
explicit certificate paths is an override for sites that want different material.

### RMS APIs NICo Calls

NICo uses a focused slice of the RMS API. The following table lists calls by workflow;
some calls serve more than one workflow:

| Workflow | RMS APIs |
| --- | --- |
| Rack maintenance firmware upgrade | `apply_firmware_object`, `get_job_status` |
| Component Manager firmware update and shelf version listing | `apply_firmware_object`, `get_job_status`, `batch_get_firmware_inventory`, `list_firmware_objects` |
| Switch system image update | `apply_switch_system_image`, `get_switch_system_image_job_status` |
| Power control | `batch_set_power_state`, `get_job_status` |
| Switch certificate installation | `configure_switch_certificate`, `get_configure_switch_certificate_job_status` |
| NVLink fabric configuration | `configure_scale_up_fabric_manager_v2`, `get_job_status`, `batch_get_scale_up_fabric_service_status` |
| Machine slot and tray enrichment | `batch_get_node_device_info` |
| Switch password rotation and decommissioning | `update_switch_system_password`, `batch_reset_switch_factory_default` |

The RMS compute backend delegates `AcPowercycle` to `CoreComponentManager`,
which uses NICo's direct Redfish pool and the endpoint's BMC credentials. This
applies to direct requests (including pre-ingestion) and queued compute maintenance.
The call returns command acceptance, with per-device Redfish errors and no RMS job ID;
hardware support depends on the device's Redfish implementation. Native RMS AC
cycling is tracked in [power-control support](https://github.com/dsx-ai-factory/infra-controller/issues/8753).
RMS switch and power-shelf backends reject `AcPowercycle`. `GracefulRestart` and
`ForceRestart` remain distinct RMS operations.

`ComponentReset` with `BMC_RESET` restarts the management controller on compute,
switch, and power-shelf trays. It accepts IDs or BMC/PMC MACs, including discovered
interfaces before ingestion, using stored or expected credentials.
NICo requires both BMC and NVOS endpoints and credentials for every switch reset
action, including before ingestion. Credentials come from Vault with expected-switch
inventory as fallback; missing required information fails per device.
Known IP/MAC conflicts are rejected before connecting; per-device failures leave
healthy peers eligible for dispatch. The vendor-default controller reset is issued
directly, without a maintenance request, host power change, or tracked job.
Success reports command acceptance, not controller recovery. An error does not
prove the reset was not applied, so callers should inspect the device before retrying.
`GetComponentResetStatus` for `BMC_RESET` is a successful no-op returning
`SUCCESS`/`COMPLETED`, without contacting the controller or requiring a prior reset.
Malformed MACs still fail validation. BMC factory reset is unsupported.

Queued compute AC cycles have dedicated maintenance phases. For hosts with managed
DPUs, maintenance checks the platform before issuing the power command; a failed
check retries without issuing the command. After the power command succeeds, Vera
Rubin hosts with managed DPUs run ingestion's onboard NIC sequence:
enable, wait at least ten seconds, disable, then wait at least ten seconds. AC cycling
re-enables these NICs, so the AC maintenance sequence restores their disabled
configuration before completing. Other platforms and hosts without managed DPUs
skip this sequence. While the request remains pending, BMC or NIC errors retain the
persisted phase for retry without resubmitting an accepted cycle. AC maintenance
uses the existing request-replacement behavior; it does not guarantee cleanup if
another request replaces it. A failed power command can be retried,
including when its response was lost; command acceptance and progress persistence
are not atomic. Explicit direct/bypass requests retain direct dispatch and do not
run this maintenance cleanup.

Firmware updates, system image updates, certificate installation, and fabric configuration run
asynchronously. RMS normally returns a job identifier when it accepts the request, and NICo
polls the matching status API until the job reaches a terminal state. Queued and in-progress
states are nonterminal.

Component Manager also provides these passive status methods through its RMS backend:

| Method purpose | RMS APIs |
| --- | --- |
| Power state | `batch_get_power_state` |
| Installed firmware | `batch_get_firmware_inventory` |
| Firmware manifest comparison | `compare_firmware_object` |
| Tracked firmware jobs | `get_job_status`, `get_switch_system_image_job_status` (switches) |

These passive methods do not submit updates or move a firmware update to its next phase.
Firmware job reads attempt to query the job identifiers recorded for each requested device.
The shared deadline can prevent some queries, and repeated device entries can repeat them.
These reads do not discover other RMS jobs. Neither an empty job list nor a
completed job establishes that an entire firmware update finished. A missing or unreadable job
does not establish update failure. Installed firmware, firmware manifest comparisons, and job
status are independent observations; one does not confirm another.

#### Switch Update Polling

Poll `GetComponentFirmwareStatus` with the switch BMC MAC against the
`nico-api` instance that submitted the NVOS job. For the CLI selector, see
[Switch firmware update status](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/component-manager/component-manager-get-firmware-update-status-switch.md).
Polling does not establish installed-firmware completion.

For switches, `get_firmware_jobs` only observes known work. The updater's `get_firmware_status`
poll can submit a queued firmware-object update after its NVOS image job completes.
Without that polling, the queued phase does not advance.
That polling must reach the `nico-api` instance that submitted the NVOS job.
The queued phase exists only in that instance's memory; restarting it before
firmware-object submission loses the phase. A poll after restart or through another
instance can report completion from the persisted NVOS job alone.

A concurrent poll adds an in-progress observation while another poll submits
the firmware-object phase or when the current snapshot lacks a newly tracked
follow-up job. A tracked failure or cancellation takes precedence in the
aggregate status. Continue polling through the firmware-object phase. The
completed NVOS job alone only confirms that phase finished.

Firmware-object polling sends the tracked job ID to `get_job_status` with
`include_child_job_states=false`. NICo requires exactly one response record whose `job_id`
matches that ID and maps its `JobExecutionState` to queued, in-progress, completed, or failed.
Empty, mismatched, duplicate, unspecified, or unrecognized evidence cannot establish
completion. Rack maintenance keeps its previous device progress and polls again; ordinary
component status reads return unknown with a diagnostic; passive job reads return
`StatusUnavailable`.

A gRPC `NOT_FOUND` result means the job is absent. Shelf status reads return unknown,
switch and compute-tray status reads return failed, rack maintenance retains progress for
later polling, and passive job reads return `JobNotFound`. A job observed in the failed
execution state remains a valid passive observation of failure. Switch system-image polling
continues to use `get_switch_system_image_job_status`.

### How a Firmware Manifest Reaches RMS

Firmware updates use a standardized firmware manifest. This JSON document names firmware
components and the locations of their artifacts. The manifest travels from NICo configuration
to RMS in four steps:

1. A rack profile declares where its manifest lives, through
   `[rack_profiles.<id>.firmware_object] url`.
2. When a rack begins a firmware upgrade, NICo resolves the profile for that rack. A rack
   profile without a `firmware_object` source skips the automatic firmware update rather than
   failing.
3. NICo fetches the document from its HTTPS URL within the configured timeout and confirms it
   parses as a JSON object. The body is capped at 16 MiB because the manifest carries metadata,
   not firmware binaries. NICo does not verify the manifest with a signature or digest.
4. NICo sends the document body **inline** to RMS as the `config_json` field of
   `apply_firmware_object`, alongside the rack identifier, the resolved node set, the firmware
   and hardware types. Automatic profile-driven maintenance has no caller token: rack firmware
   submits no token and the backend substitutes the `NOAUTH` value, while the NVOS path sends
   `NOAUTH` directly. An explicit maintenance request instead loads and sends its stored
   artifact access token.

RMS then reads the artifact URLs from the manifest body that NICo forwarded and downloads the
artifact payloads itself. The payloads do not pass through NICo. The artifact host must
therefore be reachable from the RMS namespace.

## NVSwitch and NVLink Requirements

NICo ingests and configures NVSwitches through the `[component_manager]` NVSwitch backend, and
only the `rms` backend supports those steps. NVLink partitioning calls NMX-C directly, but for
hosts in a rack it needs the switch state that RMS reports.

### NVSwitch Ingestion

After BMC time sync, preingestion checks that the NVSwitch backend is
initialized and supports NVOS password rotation. The default `rms` backend
supports rotation. The `nsm` and `mock` backends leave the switch at this step.

With an initialized RMS backend, a confirmed NVOS password version lets the
switch skip the rotation call and continue to switch certificate setup, which
also uses RMS, and then to firmware checks. First-time rotation requires a
reachable RMS service and a published site password version. Refer to
[Start the Rotation](../../operations/nvos-password-rotation.md#start-the-rotation).
After preingestion completes, Site Explorer can create an eligible switch when
`[site_explorer] create_switches = true` (the default).

### NMX-C Configuration

The rack's NVLink Domain waits in `Discovering` until every declared position
has a discovered tray and every declared switch is Ready. It then runs
maintenance, whose `ConfigureNmxCluster` step installs switch certificates and
configures NMX-C through RMS. RMS selects the primary switch, and NICo records
it with each switch's Fabric Manager status. NICo reads `rack_hardware_topology`
from the profile of the member rack with the lowest rack group index. If that
field is missing, the Domain moves to `Error`.

This step also moves the Domain to `Error` when the component manager is not
configured or an RMS certificate or Fabric Manager job fails. The Domain stays
in `Error` until a new maintenance request for the rack is accepted. Refer to
[ConfigureNmxCluster sub-states](../state_machines/nvlink_domain.md#configurenmxcluster-sub-states).

### NVLink Partitioning

When `[nvlink_config] enabled = true`, the partition monitor calls NMX-C
directly. It can continue during an RMS outage while NMX-C is reachable and
the saved switch endpoint stays eligible. An eligible switch is in a rack, is
Ready, and has an NVOS address, an OK Fabric Manager state, and a configured
control plane.

Rack lookup prefers the primary switch and can use another eligible switch in
the rack. A resolved NVLink domain requires its own eligible primary switch.
Without that endpoint, the monitor skips the domain. Unresolved domain
membership falls back to rack grouping. Hosts with no rack and no resolved
domain use per-chassis endpoints registered with
`nico-admin-cli nvlink-nmxc-endpoints`, which do not need RMS. Refer to
[Configuring NMX-C-based NVLink Partitioning](../../manuals/nvlink_partitioning.md#configuring-nmx-c-based-nvlink-partitioning).

### RMS Endpoint

An unset or empty `[rms] api_url` leaves Core without an RMS client. Refer to
[RMS Configuration](../../configuration/rms.md#api_url) for the endpoint
settings and backend requirements. `setup.sh --skip-rms` skips only the
installation. Core uses the `nico-api` chart's `rms.apiUrl`, rendered while
`rms.enabled` is `true` and defaulting to the in-cluster RMS Service. A site
TOML value overrides it.

Adding or changing the URL requires restarting `nico-api`. NICo skips an
endpoint while it waits for a Site Explorer refresh or has an exploration error.

If a certificate status check times out, NICo polls the saved RMS job again
on a later preingestion pass. If submission fails or times out, or RMS reports
a failed job, the endpoint enters `Failed`. Reconcile the RMS operation and
the switch's TLS state before clearing the endpoint error to retry preingestion.
Refer to [Switch certificates before firmware](../../operations/firmware-updates/pre-ingestion.md#switch-certificates-before-firmware).

## Key Insights

- **RMS is a backend, not a dependency of record.** NICo remains the inventory owner. RMS is
  selected per component class, so a site can route compute trays through RMS while another
  class uses a different backend.
- **The integration is config-gated at both ends.** NICo builds no RMS client without
  `[rms] api_url`, and RMS accepts no NICo traffic without matching TLS material.
- **Job-based updates.** NICo uses the returned job identifiers to follow firmware, image,
  certificate, and fabric updates until they reach a terminal state.
  Delegated compute AC cycles return Redfish command acceptance without an RMS job.
  BMC resets return command acceptance without a tracked job or verified controller recovery.
  Direct dispatch does not start a state-controller poller for a pre-ingestion switch.
  The caller must poll `GetComponentFirmwareStatus` using its BMC MAC to advance a queued
  firmware-object phase; passive `get_firmware_jobs` reads do not advance it.
- **Manifests flow through NICo; artifacts do not.** NICo hands RMS the document and RMS
  fetches the binaries, so artifact reachability is an RMS-side network requirement.
- **Shared PostgreSQL, separate database.** RMS persists to the same cluster as NICo under its
  own database and user, which keeps lifecycle decisions independent.

## Related

- [RMS Configuration](../../configuration/rms.md) — the NICo settings that enable and tune this integration
- [NVLink Domain state machine](../state_machines/nvlink_domain.md) — where rack maintenance calls into RMS
- [Switch certificate configuration](../state_machines/switch_configure_certificate.md) — the switch mTLS workflow
- [RMS external architecture](https://docs.nvidia.com/rms/documentation/architecture/external-view) — RMS northbound and southbound interfaces
- [RMS documentation home](https://docs.nvidia.com/rms/documentation/home) — deployment, operations, and hardware compatibility
