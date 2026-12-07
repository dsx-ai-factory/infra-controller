# NVLink Partitioning

NVIDIA [NVLink](https://www.nvidia.com/en-us/data-center/nvlink/) is a high-speed interconnect technology that allows for memory-sharing between GPUs. Sharing
is allowed between all GPUs in an *NVLink Partition*. An *NVLink Partition* must consist of GPUs within the same *NVLink Domain*, which can be a single NVL72 rack or two NVL36 racks cabled together.

NVIDIA Infra Controller (NICo) allows you to do the following with NVLink:

* Create, update, and delete NVLink Logical Partitions using the NICo REST API.
* Provision Instances with GPUs assigned to partitions within NVLink Domains by way of NVLink Logical Partitions, without knowledge of the underlying NVLink topology.
* Update Instances to change NVLink Logical Partition assignment for its GPUs

NICo extends the concept of an *NVLink Partition* with the *NVLink Logical Partition*, which allows users to manage NVLink Partitions without having to learn the datacenter topology.

<Note title="Compatibility note">
NVLink Partitioning is supported for GB200, GB300, and Vera Rubin (VR) compute nodes.
</Note>

<Warning title="Important">
Tenants cannot use multi-instance NVLink partitioning (GPUs on more than one Instance sharing an NVLink Partition) unless they first create an NVLink Logical Partition. NICo removes the NMX-C default partition. GPUs that are not assigned to an NVLink Logical Partition are placed in a per-tray default partition, so they can share memory only with other GPUs in the same compute tray. Refer to [Creating a NVLink Logical Partition](#creating-a-nvlink-logical-partition) for more details.
</Warning>

## Operations: Who Does What

NVLink operations are split between operator site setup against NMX-C and
tenant partition management. Notably, one operator step (fallback NMX-C endpoint
registration) is **not exposed via the REST API** and is therefore driven
through `nico-admin-cli` over gRPC. See
[Network Isolation → Who configures what, and how](network_isolation.md#who-configures-what-and-how)
for the role and interface model.

| Task | Role | Interface |
| --- | --- | --- |
| Enable NVLink; override NMX-C connection and TLS settings | Operator | **TOML** (`[nvlink_config]`) — Day 0 / rare |
| Fallback NMX-C endpoints (per chassis serial) | Operator | `nico-admin-cli nvlink-nmxc-endpoints ...` (gRPC) — not in REST |
| Create / update / delete an NVLink Logical Partition | Tenant | **REST** `.../nico/nvlink-logical-partition` · `nicocli nvlink-logical-partition create` |
| Assign or change an instance's GPUs' partition | Tenant | **REST** `.../nico/instance` (`nvLinkInterfaces`) · `nicocli instance update` |
| Inspect a machine's GPU domain placement (triage) | Operator | `nico-admin-cli machine nvlink-info show <MACHINE_ID>` (gRPC) |

The operator NMX setup (the first two rows) is detailed under
[Configuring NMX-C-based NVLink Partitioning](#configuring-nmx-c-based-nvlink-partitioning).
Certificate lifecycle setup and alerting are described in
[NMX-C Certificate Monitoring and Rotation](../operations/nvlink-certificate-rotation.md).
The tenant rows are the REST / `nicocli` flow described next.

### Creating a NVLink Logical Partition

NICo users can create NVLink Logical Partitions and plan GPU assignments using NVLink Interfaces for Instances (as described in steps **1-2**). NICo can also automatically generate NVLink Interfaces and assign them to Instances (as described in step **3**).

Both methods require step **1** for multi-instance NVLink partitioning because each one assigns GPUs by referencing an existing NVLink Logical Partition ID.

In general, the steps are:

1. The user creates a NVLink Logical Partition using the `POST /v2/org/{org}/nico/nvlink-logical-partition` [REST API endpoint](api:POST/v2/org/:org/nico/nvlink-logical-partition). NICo creates an entry in the database and returns an NVLink Logical Partition ID. At this point, there is no underlying NVLink Partition associated with the NVLink Logical Partition.

1. When creating an Instance, the user specifies NVLink Interface configuration for each GPU by referencing their preferred NVLink Logical Partition ID in the `POST /v2/org/{org}/nico/instance` [REST API endpoint request](api:POST/v2/org/:org/nico/instance).

   a. If this is the first Instance to be added to specified NVLink Logical Partitions, NICo Core will create and assign NVLink Partitions for them and add the Instance GPUs to the NVLink Partitions.

   <Note>
   To ensure that machines in the same Rack are assigned to the same NVLink Partition, an Instance Type can be created for the Rack and all Machines in the Rack assigned to the same Instance Type. Alternatively users can use the [Batch Instance creation REST API endpoint](api:POST/v2/org/:org/nico/instance/batch) and set `topologyOptimized` to `true`.
   </Note>

1. If the user does not want to specify NVLink Interfaces for each GPU when creating an Instance, they can:

   a. Create a new VPC by specifying a value for `nvLinkLogicalPartitionId` or update an existing VPC with no Instances to set the `nvLinkLogicalPartitionId` attribute. We will refer to this as the *default NVLink Logical Partition* for the VPC.

   b. When creating an Instance in this VPC, user does not need to specify NVLink Interfaces, NICo will automatically generate NVLink Interfaces for the Instance and assign them to the VPC's NVLink Logical Partition.

   c. All Instances created within this VPC will have their GPUs assigned to the same NVLink Partition as long as the Instances end up in the same Rack.

   d. If there is no space in the Rack where the NVLink Partition for an NVLink Logical Partition is located, NICo will create a new NVLink Partition in a different Rack for the same NVLink Logical Partition and continue to assign the Instance GPUs to it.

<Warning title="Important">
If Instances are in different Racks, they will not be able to share memory with each other despite having the same NVLink Logical Partition.
</Warning>

### Updating an Instance to change NVLink Logical Partition assignment for its GPUs

If a NICo user wants to update an Instance to change NVLink Logical Partition assignment for its GPUs, they can do so by calling the `PATCH /v2/org/{org}/nico/instance/{instance-id}` [REST API endpoint](api:PATCH/v2/org/:org/nico/instance/:instanceId).

Omit `nvLinkInterfaces` or send `null` to keep the current assignments. A supplied
list defines the complete set of desired assignments. Include the
`deviceInstance` and `nvLinkLogicalPartitionId` for each assignment you want to
keep. Omit a GPU from the list to remove its assignment. Send `[]` to clear all
assignments where the VPC rules permit it.

If the VPC has a default NVLink Logical Partition and the Instance has NVLink
Interfaces with a status other than `Deleting`, a supplied list must match all
of those GPU-to-partition assignments in any order. A change to the set returns
HTTP 400. Exact matches still undergo NVLink validation. An accepted repeat
preserves the assignments and sets the Instance status to `Configuring`. If the
Instance has no NVLink Interfaces outside `Deleting`, it can accept new
assignments.

### Remove GPU Partition Assignments

Change assignments while the Instance is `Ready`, before requesting
deprovisioning. Where the VPC permits replacement, this request assigns GPU 0
to the specified partition and requests removal of all other assignments.

```json
{
  "nvLinkInterfaces": [
    {
      "deviceInstance": 0,
      "nvLinkLogicalPartitionId": "505e07bc-86bf-489a-807d-92dc8b80e6ff"
    }
  ]
}
```

Where the VPC permits replacement, clear all assignments with `{"nvLinkInterfaces": []}`.

A GPU can remain in its previous physical partition after the REST API stops
returning its `Deleting` interface. Use the
[per-machine placement check](#verifying-a-tenants-nvlink-placement) to inspect the
last observed placement. To confirm removal, ask your site operator to verify
that the previous physical partition's current NMX-C membership excludes the
affected GPU.

Deprovisioning an Instance also removes its GPU assignments.

### Deleting an NVLink Logical Partition

A NICo user can call [`DELETE /v2/org/{org}/nico/nvlink-logical-partition/{nvLinkLogicalPartitionId}`](api:DELETE/v2/org/:org/nico/nvlink-logical-partition/:nvLinkLogicalPartitionId) to delete an NVLink Logical Partition. This call will only succeed if there are no active Instances associated with the NVLink Logical Partition.

### Retrieving NVLink Partition Information for an Instance

A NICo user can call [`GET /v2/org/{org}/nico/instance/{instance-id}`](api:GET/v2/org/:org/nico/instance/:instanceId) to retrieve the Instance's stored `nvLinkInterfaces`. Each record identifies the GPU by `deviceInstance` and its assigned partition by `nvLinkLogicalPartitionId`. The `nvLinkDomainId` field is `null` until the physical domain is known. A GPU can appear more than once while earlier bindings are `Deleting`. That status means REST has marked the binding for removal. To confirm physical removal, check the previous partition's current NMX-C membership.

### Default NVLink Logical Partition for a VPC

**A VPC default is optional.**
VPCs can be created with or without a default NVLink Logical Partition.

**How the VPC default works**

When `nvLinkLogicalPartitionId` is set on the VPC, you can omit `nvLinkInterfaces`
from Create Instance and Batch Create Instances requests. NICo assigns every
NVLink-capable GPU to the VPC's NVLink Logical Partition.

The default also restricts changes to existing GPU assignments on Instance
updates. Multiple VPCs can use the same NVLink Logical Partition. The Instance
rows in the table below apply to creation.

**You can also manage NVLink at the Instance level**
If you want finer control, leave `nvLinkLogicalPartitionId` unset on the VPC and specify `nvLinkInterfaces` directly on Create Instance — each entry binds a specific `deviceInstance` (GPU) to an explicit `nvLinkLogicalPartitionId`, so different GPUs in the same instance (or across Instances in the same VPC) can operate in different NVLink Logical Partitions.

**Summary**

| Configuration | Behavior |
| ------------- | -------- |
| VPC has `nvLinkLogicalPartitionId`, Instance creation omits `nvLinkInterfaces` or sends an empty list | NICo assigns all NVLink-capable GPUs to the VPC's NVLink Logical Partition |
| VPC has `nvLinkLogicalPartitionId`, Instance creation specifies `nvLinkInterfaces` as a non-empty list | NICo assigns only the GPUs in that list. Each entry must reference the VPC’s default partition. |
| VPC doesn't have `nvLinkLogicalPartitionId` set, Instance creation specifies `nvLinkInterfaces` | Per-GPU NVLink Logical Partition assignments are used |
| Same `nvLinkLogicalPartitionId` on multiple VPCs | Allowed — no implicit exclusivity |

### How NICo Reconciles NVLink State

NICo runs a periodic monitor against NMX-C to keep the actual NVLink
partition topology aligned with the desired state implied by tenant instance
configurations. The behaviour matters whenever an operator is
diagnosing latency between an API call and an instance becoming `Ready`.

Each reconciliation pass does the following:

1. Loads every NVLink Logical Partition and every NVLink Physical Partition
   from the NICo database.
1. Resolves the NMX-C endpoint for each chassis and queries its current
   partition list, compute nodes, and GPU membership.
1. Updates the per-host
   [`NvlinkUnhealthy`](../architecture/health/health_probe_ids.md#nvlinkunhealthy)
   health report when the GPU-health query succeeds. Its `PreventAllocations`
   alerts block normal allocation while they remain in aggregate host health.
   See the linked probe contract for recovery, hardware replacement, manual
   removal, and allocation exceptions.
1. Raises or clears the per-rack
   [`NmxcUnreachable`](../architecture/health/health_probe_ids.md#nmxcunreachable)
   health report. A rack whose NMX-C could not be used for
   `nvlink_config.partition_monitor_unreachable_alert_after` consecutive passes
   (default `3`) gets a `Hardware` alert naming the endpoint and the failing
   step; the first pass that reaches NMX-C again clears it. The alert does not
   block allocations.
1. Compares observed state against desired state.
1. Issues create / update / remove operations to the fabric-management
   service to converge it onto desired state.
1. Removes NICo's record of any stale physical partition in the chassis's domain
   that NMX-C has not listed on two consecutive checked passes unless NMX-C lists
   it again before the pass ends.
1. After every chassis has been checked, removes NICo's record of any physical
   partition whose NVLink domain no managed host belongs to, such as after NMX-C
   restarts with a new domain UUID. Nothing is removed this way while any host's
   domain is unknown for the pass.
1. Updates per-machine GPU status observations in the NICo database. The
   per-instance `configs_synced.nvlink` field is derived from these
   observations and is what gates the instance's `Ready` state.

Cadence is set by `nvlink_config.monitor_run_interval` (default `60s`). The
idle time before the next pass depends on how long a pass took and on
whether it applied changes, checked in this order:

1. A pass that ran longer than the interval idles a quarter of the interval,
   even when it applied changes, so the monitor never runs back to back. The
   pass counts into
   `carbide_nvlink_partition_monitor_iteration_overruns_total` and logs a
   warning.
1. A pass within the interval that applied changes is rechecked after one
   second, or after the interval when that is shorter.
1. Any other pass idles for the remainder of the interval, but at least a
   quarter of it.

With the default interval, a 61 s pass that applied changes idles 15 s
rather than one second. The partition owners accept a couple of minutes of
staleness, so a site whose passes overrun at `60s` can set `120s`. On 556
simulated racks with `partition_monitor_max_concurrent_groups = 64`, a pass
took 27 to 33 s before unchanged groups were skipped, and with skipping the
mean pass on the same fleet was about 10 s. Chassis and racks are reconciled in
parallel, at most `nvlink_config.partition_monitor_max_concurrent_groups`
(default `16`, documented range 1 to 256) at a time.

Not every chassis or rack is contacted on every pass. A group is skipped when
its database inputs (hosts, instances and their NVLink configs, GPU inventory,
admin-network state, physical partitions in its domain, and the deleted Logical
Partitions those physical partitions belong to) are unchanged since its last
successful check, every instance in it has its NVLink config applied, and its
full check is not due. Full checks run every
`nvlink_config.partition_monitor_full_check_interval` (default `10m`),
staggered per group so they spread evenly over the interval, and catch changes
made on the NMX-C side. A group whose check failed, or that applied changes, is
checked again on the next pass. A group whose GPU health could not be fetched,
or whose health report write failed, is also checked again on the next pass.
Setting the interval to `0s` disables skipping.
While a group is skipped its per-domain `nmxc_partition_count`,
`nmxc_gpu_count`, and `nmxc_compute_node_count` gauges keep the values of its
last full check, and `machine_status_updates_count` counts only machines in the
groups that were checked. GPU health is read only during a check, so on a
skipped group the `health` labels of `nmxc_gpu_count` and the `NvlinkUnhealthy`
host alert that blocks allocations refresh at the full-check interval, up to
`10m` by default. Lower `partition_monitor_full_check_interval`, or set it to
`0s`, where faster health detection matters more than NMX-C load. The switches
and power shelves of a skipped rack are checked for a missing or different
domain UUID, and the UUID observed at the rack's last full check is republished
only when one is found, so a switch or power shelf added to the rack since then
receives it on the next pass.

#### Metrics

The monitor exposes metrics under the
`carbide_nvlink_partition_monitor_*` namespace. Useful ones:

| Metric | Use | `health` values |
| ------ | --- | --------------- |
| `carbide_nvlink_partition_monitor_iteration_latency_milliseconds` | Time per reconcile pass | |
| `carbide_nvlink_partition_monitor_stage_latency_milliseconds` | Time per stage, by `stage`: `fleet_load` once per pass, `group_hello`, `group_domain_publish`, `group_inventory`, and `group_status_write` once per chassis or rack that ran them, `group_apply` once per chassis or rack that issued NMX-C operations or wrote `nvlink_info`, `null_observations` once per pass that cleared observations | |
| `carbide_nvlink_partition_monitor_groups_total` | Counter of chassis and racks finished, by `outcome`: `reconciled`, `operations_failed` (NMX-C was reached but an operation failed, so the group is rechecked next pass), `health_not_recorded` (every operation completed but GPU health could not be fetched or its host alert write failed, so the group is rechecked next pass), `skipped_unchanged`, or `unreachable`. In steady state most groups are `skipped_unchanged` and about one full-check interval's worth per pass are `reconciled` | |
| `carbide_nvlink_partition_monitor_iteration_overruns_total` | Counter of passes that ran longer than `monitor_run_interval`. Nonzero in steady state means the fleet outgrew the interval | |
| `carbide_nvlink_partition_monitor_nmxc_op_latency_milliseconds` | Per-operation latency against NMX-C | |
| `carbide_nvlink_partition_monitor_nmxc_changes_applied_total` | Counter of changes issued; nonzero in steady state is an anomaly | |
| `carbide_nvlink_partition_monitor_nmxc_connect_error_count` | Connection failures to any NMX-C endpoint | |
| `carbide_nvlink_partition_monitor_num_logical_partitions` | Logical-partition count NICo is tracking | |
| `carbide_nvlink_partition_monitor_num_physical_partitions` | Physical-partition count NICo is tracking | |
| `carbide_nvlink_partition_monitor_nmxc_partition_count` | Partition count NMX-C reports, by `nvlink_domain_uuid` and `health` | `healthy`, `degraded_bw`, `degraded`, `unhealthy`, `unknown` |
| `carbide_nvlink_partition_monitor_nmxc_gpu_count` | GPU count NMX-C reports, by `nvlink_domain_uuid` and `health`; the same data drives the per-host `NvlinkUnhealthy` alert | `healthy`, `degraded`, `no_nvlink`, `degraded_bw`, `unknown` |
| `carbide_nvlink_partition_monitor_nmxc_compute_node_count` | Compute-node count NMX-C reports, by `nvlink_domain_uuid` and `health` | `healthy`, `degraded`, `unhealthy`, `unknown` |

### Instance Release and Logical Partition Deletion

When an instance is released (via `ReleaseInstance`):

1. The instance's NVLink configuration is cleared from the database.
1. The monitor observes that GPUs previously assigned to the instance
   are no longer requested in any live partition.
1. The monitor removes those GPUs from their NMX-C partitions.
1. Once all NVLink state is removed, the machine's GPU status observation
   reflects an empty domain assignment and the host becomes eligible for
   reuse.

When a Logical Partition is deleted, every underlying NVLink Physical
Partition on each NMX-C endpoint backing it is also deleted. The
deletion is rejected if any instance still references the Logical
Partition.

When a host is force-deleted, the instance running on it is implicitly
released. The monitor only removes GPUs from partitions for hosts that NICo
still manages, so it removes them once the host is rediscovered. If the
host's compute tray is physically moved or replaced instead, isolate the tray
first, as described in
[Moving or Replacing a Compute Tray](#moving-or-replacing-a-compute-tray).

### Moving or Replacing a Compute Tray

Remove a compute tray's GPUs from every NVLink partition before the tray leaves
its slot. NMX-C tracks partition membership by GPU UID and by slot location. If
a tray is moved or replaced while its GPUs are still in a partition, NMX-C keeps
the old UIDs as members but gives the slot's membership to the GPUs installed
next. It then rejects every create, add, and remove request that would reconcile
the two. The only known recovery is an NMX-C factory reset, which disrupts every
tray in the NVLink domain.

1. Mark the host with the `compute-tray-due-for-swap` template:

   ```bash
   nico-admin-cli machine health-report add <machine-id> \
     --template compute-tray-due-for-swap --message "<ticket>"
   ```

   The template blocks new allocations and carries the
   [`IsolateFromNvLinkPartitions`](../architecture/health/health_alert_classifications.md#isolatefromnvlinkpartitions)
   classification. On its next pass, the monitor removes every GPU on the host
   from every NVLink partition, tenant or tray default, and keeps them out while
   the mark remains. It does so even if the host has an instance, which cuts
   that instance's NVLink connectivity to the rest of its partition.

1. Wait until the monitor reports `NvlinkIsolated` under the `nvlink-isolation`
   health report source:

   ```bash
   nico-admin-cli -f json machine health-report show <machine-id> \
     | jq -r '.[].report | select(.source == "nvlink-isolation") | (.successes[]?.id, .alerts[]?.message)'
   ```

   `NvlinkIsolated` means NMX-C lists none of the host's GPUs in any partition.
   Any other output, including no output, means the tray must stay in its slot:
   a message names the GPUs still in a partition or states that isolation
   cannot be confirmed, and no output means the monitor has not checked the host
   since it was marked. For details, see
   [NVLink isolation health probe identifiers](../architecture/health/health_probe_ids.md#nvlink-isolation-health-probe-identifiers).

1. Keep the mark until the tray is out of its slot, and force-delete the host
   only after that. Force-deletion removes the mark, and while the tray is
   still installed, Site Explorer can rediscover it as an unmarked host whose
   GPUs the monitor returns to `tray_partition_<slot>`.

Removing the tray and ingesting its replacement follow the site's hardware
replacement process.

### Configuring NMX-C-based NVLink Partitioning

NMX-C is the supported gRPC control path for NVLink partition management.

<Note title="Compatibility note">
NMX-M is no longer supported. The legacy
`nico-admin-cli credential add-nmx-m` and `delete-nmx-m` command names remain
available temporarily so existing scripts receive a clear unsupported error;
they do not modify credentials.
</Note>

Enable NVLink partitioning, and configure the NMX-C client when the defaults
described below do not fit the site, under `[nvlink_config]`:

```toml
[nvlink_config]
enabled = true
monitor_run_interval = "60s"
# Consecutive passes a rack's NMX-C must be unusable before its
# NmxcUnreachable alert is raised; the first reachable pass clears it.
partition_monitor_unreachable_alert_after = 3

# TLS material for NMX-C. The CA path defaults when nico-api finds a
# ca.crt (see below); otherwise set it, because the certificate monitor
# requires it. Configure the client certificate and key together when
# NMX-C requires mTLS.
nmx_c_tls_ca_cert_path     = "/etc/nico/nmxc/ca.pem"
nmx_c_tls_client_cert_path = "/etc/nico/nmxc/client.crt"
nmx_c_tls_client_key_path  = "/etc/nico/nmxc/client.key"
nmx_c_tls_authority        = "nmxc.example.internal"
nmx_c_endpoint_port        = 9370

allow_insecure = false

# TCP reachability checks of ready switches, raising the SwitchUnreachable
# (NVOS, every switch) and NmxtUnreachable (NMX-T, primary switches) switch
# health alerts after consecutive failures. They run whenever `enabled` is
# true above; set `enabled` here to run or stop them independently.
[nvlink_config.switch_reachability]
run_interval = "60s"
unreachable_alert_after = 3
```

| Field | Purpose |
| ----- | ------- |
| `nmx_c_tls_ca_cert_path` | PEM containing the CAs that verify NMX-C over HTTPS. It is the only trust source: neither the partition monitor nor the certificate monitor uses the system trust store |
| `nmx_c_tls_client_cert_path` | Optional client certificate for mTLS to NMX-C. Set it together with `nmx_c_tls_client_key_path`. `nico-api` rejects a configuration with only one of these paths during configuration loading, even when `nvlink_config.enabled = false`. |
| `nmx_c_tls_client_key_path` | Optional client key matching the certificate above. Set it together with `nmx_c_tls_client_cert_path`. `nico-api` rejects a configuration with only one of these paths during configuration loading, even when `nvlink_config.enabled = false`. |
| `nmx_c_tls_authority` | Optional override for the expected server name during certificate verification (SNI / hostname check) |
| `nmx_c_endpoint_port` | Optional gRPC port used when deriving an endpoint from a switch NVOS IP; defaults to `9370` |
| `allow_insecure` | Development option that can select plaintext HTTP for rack-derived endpoints when no client certificate and key are configured. It does not disable certificate-monitor TLS verification |

`enabled` defaults to `false`. Set it to `true` in the site configuration,
or set the nico-api Helm chart value `nvlink.enabled`, which the site
configuration overrides. The certificate monitor's
`nmx_c_certificate_rotation.enabled` follows `enabled` unless it is set.

<Warning>
On a rack with running instances, the first partition monitor pass removes
the NMX-C default partition and any NMX-C partition NICo did not create, so
those instances lose NVLink connectivity until tenants configure NVLink
partitions through NICo. Enable partitioning before instances are created, or
schedule the change accordingly.
</Warning>

When either setting is `true`, `nico-api` fills in unset TLS settings at
startup:

* **Client certificate, key, and authority.** When none of the four
  `nmx_c_tls_*` keys is set, `nico-api` uses `tls.crt` and `tls.key` from the
  nico-api Helm chart's `nvSwitchTls.nicoClient` mount,
  `/var/run/secrets/nvswitch-client`, and sets `nmx_c_tls_authority` to
  `initial_domain_name`. Setting any `nmx_c_tls_*` key disables these three
  defaults.
* **CA bundle.** When `nmx_c_tls_ca_cert_path` is unset and NMX-C is reached
  over HTTPS, `nico-api` uses `ca.crt` from that mount, or else
  `/var/run/secrets/nico-roots/ca.crt`. This applies regardless of the other
  keys.

The authority default only works when `initial_domain_name` is set and
matches a DNS SAN of the certificate NMX-C presents. On switches whose server
certificate is issued by RMS, set it to the same value as RMS's
`apiServer.dnsDomain`. Without it, `nico-api` verifies each NMX-C endpoint
against its own host, the switch NVOS IP for rack endpoints, and the TLS
handshake fails for certificates that carry only a DNS name.

The
[`NvLinkConfig` reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#nvlinkconfig)
describes exactly when each default applies.

Rack-associated machines use the NVOS IP of a ready Fabric Manager
control-plane switch in the rack. Machines without a rack association use an
explicit mapping stored in the database, keyed by chassis serial:

```bash
nico-admin-cli nvlink-nmxc-endpoints create \
    --chassis-serial <serial> \
    --endpoint https://nmxc-host:443

nico-admin-cli nvlink-nmxc-endpoints show
```

`update` and `delete` subcommands follow the same pattern. The partition
monitor picks up new mappings for unassociated machines on the next iteration;
no restart is required. Separately, the certificate monitor can use a chassis
mapping as an alert-only fallback when no ready rack endpoint exists. It cannot
request automatic rotation for that target because the mapping does not
identify an actionable rack.

The TLS material in TOML applies uniformly to every NMX-C endpoint NICo
talks to. Per-endpoint credential overrides are not currently supported;
deploy a uniform trust posture across the site's NMX-C control plane.

The machine → NMX-C GPU mapping (`nvlink_info`) needs no operator step.
Machines discovered after NVLink partitioning is enabled are populated during
discovery, and the NVLink partition manager populates or repairs the mapping
for any managed machine whose `nvlink_info` is missing, records a different
NVLink domain than NMX-C reports, has a blank chassis serial, or lists a
different set of GPU fabric GUIDs than the machine's discovered hardware. GPU
order and numbering are not compared. The partition manager rebuilds the GPU
list from discovered hardware only when discovery reported platform
information for every GPU, with one non-blank chassis serial, a non-zero module
ID, and a unique, non-zero fabric GUID; otherwise it keeps the stored GPU list.
It also keeps the stored GPU list of a machine marked for NVLink isolation.
`nico-admin-cli machine nvlink-info populate` is retained only
as a deprecated compatibility command and always returns an error; inspect the
stored mapping with `nico-admin-cli machine nvlink-info show <machine-id>`.

To monitor the certificate presented by those endpoints and request rotation
before expiry, follow
[NMX-C Certificate Monitoring and Rotation](../operations/nvlink-certificate-rotation.md).

### Verifying a Tenant's NVLink Placement

After an instance has been created and the monitor has had at least one
opportunity to run, you can confirm correct placement with the
following checks. There is no single all-in-one health command; the steps
below should be repeatable as a checklist.

1. **Monitor is running.**
   `carbide_nvlink_partition_monitor_iteration_latency_milliseconds` is being
   recorded. Evaluate the recent increase or rate of
   `carbide_nvlink_partition_monitor_nmxc_connect_error_count` over a time
   window appropriate to the reconcile interval; its historical total alone
   does not indicate a current connection problem.
1. **Logical-partition count matches expectation.**
   `carbide_nvlink_partition_monitor_num_logical_partitions` reflects
   the partitions a site planner expects to exist. A sudden change is
   worth correlating with recent tenant API activity.
1. **Per-instance configuration has converged.** The instance's
   `InstanceStatus` reports `configs_synced.nvlink = true` and the
   `nvLinkInterfaces` list on the instance shows the expected
   `nvLinkLogicalPartitionId` and `nvLinkDomainId` for each desired assignment.
1. **Per-machine GPU placement.**

   ```bash
   nico-admin-cli --format json machine show <machine-id>
   ```

   The `status.nvlink.gpu_status` list holds the machine's NVLink GPU status
   observations: the `domain_id` of each GPU and the `partition_id` and
   `logical_partition_id` it is currently assigned to. Use this to confirm
   that two instances expected to share an NVLink Logical Partition have
   actually landed in the same NVLink Domain — instances in different
   Domains cannot share GPU memory regardless of having the same
   Logical Partition ID. To see the machine's stored Domain and GPU mapping,
   run `nico-admin-cli machine nvlink-info show <machine-id>`.
1. **Cleanup after release.** After releasing an instance, the same
   `status.nvlink.gpu_status` output should show no `partition_id` or
   `logical_partition_id` on the affected GPUs within one or two reconcile
   intervals. Failure
   to clear indicates the monitor could not remove the GPU from its NMX-C
   partition; investigate the corresponding connect-error and op-latency
   metrics.
