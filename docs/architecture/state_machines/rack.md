# On-Demand Rack Maintenance

On-demand maintenance allows an operator to trigger a maintenance cycle through a rack. The request is addressed by `rack_id`, but it runs on the rack's [NVLink Domain](nvlink_domain.md): the rack must belong to exactly one Domain, and that Domain must be in the **Ready** or **Error** state. The [rack state machine](rackstatemachine.md) does not run maintenance. The request supports both **full** and **device** scoping: the caller can optionally specify which machines, switches, or power shelves to maintain, and which maintenance **activities** to perform.

<a id="scope-full-rack-vs-partial-rack"></a>

## Scope: Full vs Device Scope

The maintenance request carries an optional **`MaintenanceScope`** that specifies which devices to include:

| Scenario | `machine_ids` | `switch_ids` | `power_shelf_ids` | Effect |
| :------- | :------------ | :----------- | :---------------- | :----- |
| Full | *(empty)* | *(empty)* | *(empty)* | Every declared compute and switch member of the Domain, in every member rack, and the power shelves of each member rack. |
| Machines only | `[id1, id2]` | *(empty)* | *(empty)* | Only the specified machines are reprovisioned and firmware-upgraded. Switch steps and power shelves are skipped. |
| Mixed | `[id1]` | `[sid1]` | *(empty)* | Only the listed machines and switches are maintained; power shelves are skipped. |

When no device IDs are specified (all three lists empty), the scope is **full**. Because maintenance runs on the Domain, a full request made through one rack of a multi-rack Domain maintains every member rack. Listed devices must belong to the rack named in the request, and a device-scoped request applies only to that rack (`requested_rack_ids`). Component Manager firmware updates (`UpdateComponentFirmware`) whose devices span several member racks of one Domain are submitted as one request covering those racks; devices in racks of different Domains are rejected together, and nothing is scheduled.

Power shelves are not Domain members. Firmware covers the power shelves of a member rack only when that rack also has a compute or switch target, so a request that lists only power shelves updates none.

## Activities

The request can specify which **maintenance activities** to perform. An empty list selects all activities except the power sequence. On-demand compute-host reboots require an explicit `PowerSequence` activity. The following table lists the available activities.

| Activity | Proto `oneof` variant | Per-activity config | Description |
| :------- | :-------------------- | :------------------ | :---------- |
| Firmware Upgrade | `FirmwareUpgradeActivity` | `firmware_version`: SOT JSON (required for explicit selection). `components`: empty selects all. `access_token`: optional. `force_update`: defaults to false. | Reprovisioning and firmware upgrade through the rack firmware backend, one job per member rack. |
| NVOS Update | `NvosUpdateActivity` | `config_json`: SOT JSON passed to RMS `ApplySwitchSystemImage` (required for explicit selection). `access_token`: optional. | NVOS image update and NVOS admin password recovery for scoped switches, one job per member rack. |
| Power Sequence | `PowerSequenceActivity` | None | Gracefully reboot every declared compute member of the Domain before NMX-C configuration; device scope does not narrow this batch. |
| Configure NMX Cluster | `ConfigureNmxClusterActivity` | None | NMX cluster configuration. Supported when the Domain's member switches are in one rack. |

Each activity is represented as a `MaintenanceActivityConfig` message with a `oneof activity` field. The `oneof` discriminant identifies the activity type, and each variant carries only the configuration fields relevant to that activity.

Selected activities execute in firmware upgrade, NVOS update, power sequence, then NMX-C configuration order, regardless of request ordering. An on-demand NVOS update alone does not reboot compute hosts. See [Maintenance](nvlink_domain.md#maintenance) for each step's behavior.

### Firmware Configuration Source

The update configuration depends on how maintenance was requested:

| Trigger | Configuration source |
| :------ | :------------------- |
| Domain ingestion | Domain profile `firmware_object` |
| On-demand, activities omitted or empty | Domain profile `firmware_object` |
| On-demand, explicit firmware upgrade | SOT JSON in `FirmwareUpgradeActivity.firmware_version` |
| On-demand, explicit NVOS update | SOT JSON in `NvosUpdateActivity.config_json` |

Explicit update activities require nonempty, valid JSON; the API rejects missing or invalid JSON. Despite its name, `firmware_version` carries SOT JSON, not a firmware record ID. All activities in one request must carry the same access token. Omitted or empty access tokens are passed to RMS as `NOAUTH`. The token is not stored in the maintenance request: the API stores it as a credential for each member rack of the Domain, and the Domain does not start the request until those credentials are stored.

Every member rack is maintained with the Domain profile: the rack profile of the Domain's member rack at the lowest rack group index. Without a known Domain profile, or when it has no firmware object, implicit update steps are skipped. The NVOS step instead enters `Error` if a targeted switch is already waiting for an NVOS update from this Domain. An explicit source requires the Domain profile to be known.

## Flow

```text
Caller ──▶ OnDemandRackMaintenance(rack_id, scope)
             │ 1. validate rack, activities, and device IDs
             │ 2. lock rack, resolve its single NVLink Domain, lock Domain
             │ 3. check pending request, Domain state, shared racks
             │ 4. write scope to Domain config, reset per-rack jobs
             │ 5. store access token per member rack, release request
             ▼
          NVLink Domain state controller (Ready or Error)
             │ 6. enter Maintenance(FirmwareUpgrade(Start))
             ▼
          Firmware ─▶ NVOS ─▶ PowerSequence ─▶ ConfigureNmxCluster ─▶ Completed ─▶ Ready
          (each step runs only when selected; after the last one, Completed)
```

1. The caller invokes the `OnDemandRackMaintenance` gRPC method with a `rack_id` and an optional scope. The handler rejects an unknown rack, invalid activities, malformed device IDs, and device IDs that do not belong to the rack.
1. It locks the rack and resolves the single NVLink Domain that declares positions in it, then locks the Domain.
1. If the Domain already holds the same request (same devices and activities), the call succeeds without change. A different pending request is rejected. Otherwise the Domain must be `Ready` or `Error`, and none of its member racks may be declared by another Domain.
1. It stamps the scope with `requested_at` and `requested_rack_ids`, writes it to the Domain's `maintenance_requested`, and clears the Domain's per-rack firmware jobs when firmware upgrade is selected. It clears the per-rack NVOS jobs when the scope covers switches and selects firmware upgrade or NVOS update. When a token must be stored, it also sets `maintenance_credentials_pending`.
1. After the transaction commits, it stores the access token for each member rack and then clears `maintenance_credentials_pending`.
1. On the next iteration, the Domain's `Ready` or `Error` handler enters `Maintenance` at `FirmwareUpgrade(Start)`. Device requests carry the initiator `nvlink-domain-{id}`.
1. After maintenance completes, the Domain returns to `Ready`. No validation runs.

## gRPC API

**Service methods** (in `NICo` service):

```protobuf
rpc OnDemandRackMaintenance(RackMaintenanceOnDemandRequest) returns (RackMaintenanceOnDemandResponse);
rpc TerminateRackMaintenance(RackMaintenanceTerminateRequest) returns (RackMaintenanceTerminateResponse);
```

**Messages**:

```protobuf
message FirmwareUpgradeActivity {
  string firmware_version = 1;  // SOT JSON, required for explicit selection
  repeated string components = 2;  // empty = all components
  optional string access_token = 3;  // omitted/empty = NOAUTH
  bool force_update = 4;
}
message NvosUpdateActivity {
  reserved 1;
  reserved "firmware_object_id";
  string config_json = 2;  // SOT JSON, required for explicit selection
  optional string access_token = 3;  // omitted/empty = NOAUTH
}
message ConfigureNmxClusterActivity {}
message PowerSequenceActivity {}  // explicit graceful compute-host reboot

message MaintenanceActivityConfig {
  oneof activity {
    FirmwareUpgradeActivity firmware_upgrade = 1;
    ConfigureNmxClusterActivity configure_nmx_cluster = 2;
    PowerSequenceActivity power_sequence = 3;
    NvosUpdateActivity nvos_update = 4;
  }
}

message RackMaintenanceScope {
  repeated string machine_ids = 1;
  repeated string switch_ids = 2;
  repeated string power_shelf_ids = 3;
  repeated MaintenanceActivityConfig activities = 4;  // empty = all except power sequence
}

message RackMaintenanceOnDemandRequest {
  common.RackId rack_id = 1;
  RackMaintenanceScope scope = 2;  // unset/empty = full scope, non-power activities
}

message RackMaintenanceOnDemandResponse {}

message RackMaintenanceTerminateRequest {
  common.RackId rack_id = 1;
}

message RackMaintenanceTerminateResponse {}
```

`TerminateRackMaintenance` resolves the rack's Domain, accepts the request only while the Domain is in `Maintenance`, and records the termination request. It returns before the Domain transitions to `Error`. See [Termination](nvlink_domain.md#termination).

## Component Manager Integration

The `UpdateComponentFirmware` gRPC endpoint provides a higher-level interface for firmware updates. It submits firmware through rack maintenance in these cases:

- **Compute trays, switches, and power shelves**, when the Component Manager setting for that type (`compute_tray_use_state_controller`, `nv_switch_use_state_controller`, or `power_shelf_use_state_controller`) is enabled and the request does not set `bypass_state_controller`. For compute trays, only rack-scale machines use this path.
- **Racks**, always. `bypass_state_controller` is rejected for this target.

### How it works

1. **Group by rack** — device targets are grouped by their rack.
1. **Resolve the source** — for device targets, an empty `target_version` is replaced by the rack profile's `firmware_object`; this requires all targets to be in one rack. Otherwise `target_version` must be valid SOT JSON.
1. **Build the maintenance request** — device targets from every rack form one request listing each rack's device IDs; a `Racks` target builds one full-scope request per rack. Each request carries a `FirmwareUpgrade` activity carrying the SOT JSON as `firmware_version`. For switches, the NVOS component is requested as an `NvosUpdate` activity with the same JSON; the `FirmwareUpgrade` activity is omitted when NVOS is the only selected component.
1. **Delegate** — device targets are written as one request to the NVLink Domain that owns all of their racks. Racks in different Domains are rejected together, and nothing is scheduled. Each rack of a `Racks` target is submitted as an `OnDemandRackMaintenance` call, so racks of one Domain resolve to the same full-scope request.
1. **Return results** — each device's `ComponentResult` reports whether the request was scheduled.

```text
┌──────────────┐      ┌──────────────────────┐      ┌──────────────────────┐
│ Caller       │─────▶│ UpdateComponent      │─────▶│ Rack maintenance     │
│              │      │ Firmware (gRPC)      │      │ request              │
└──────────────┘      └──────────┬───────────┘      └──────────┬───────────┘
                                 │                             │
                      ┌──────────▼───────────┐      ┌──────────▼───────────┐
                      │ Group devices by     │      │ Write one request to │
                      │ rack_id              │      │ the racks' Domain    │
                      └──────────────────────┘      └──────────┬───────────┘
                                                               │
                                                    ┌──────────▼───────────┐
                                                    │ Domain State Machine │
                                                    │ Ready → Maintenance  │
                                                    │ (FirmwareUpgrade/    │
                                                    │  Start)              │
                                                    └──────────────────────┘
```

### Example: compute tray firmware upgrade

1. The caller sends `UpdateComponentFirmware` with `ComputeTrays { machine_ids: [machine-001, machine-002] }` and the SOT JSON object encoded in `target_version`.
1. Both machines are found in `rack_id = rack-42`.
1. One maintenance request is written to the Domain containing `rack-42` with `machine_ids = [machine-001, machine-002]` and a `FirmwareUpgrade` activity carrying that same JSON in `firmware_version`. Had the machines been in two member racks of that Domain, the same single request would list both racks.
1. The Domain containing `rack-42` runs the firmware upgrade for those machines, using the supplied JSON rather than looking up a firmware record ID.

## Preconditions

The `OnDemandRackMaintenance` handler rejects the request if:

- The rack does not exist.
- An activity entry has no activity set, an explicit update activity has missing or invalid SOT JSON, or activities carry different access tokens.
- Any provided device ID is **malformed**, or does not belong to the rack.
- The rack is in **no NVLink Domain** or in **more than one**. A rack outside any Domain has no rack maintenance. A firmware update of one of its ingested devices succeeds only when it bypasses the state controller: the Component Manager `*_use_state_controller` setting for that device type is disabled, or the request sets `bypass_state_controller`. Otherwise the update is routed to rack maintenance and rejected here. A rack-target firmware update always uses rack maintenance and rejects `bypass_state_controller`.
- The Domain is being deleted, or one of its member racks is also declared by another Domain.
- A **different** maintenance request is already pending on the Domain. Repeating the pending request succeeds.
- The Domain is **not in `Ready` or `Error`**.

If storing the access token fails, the call returns an error. The request it wrote is withdrawn while it is still pending on a `Ready` or `Error` Domain and still waiting for its tokens; a request the Domain already started fails on the missing token.

## RBAC

The `OnDemandRackMaintenance` and `TerminateRackMaintenance` permissions are granted to the `ForgeAdminCLI` principal.

## Failure Handling

If Domain maintenance enters `Error` (for example, a device upgrade fails, a backend is not configured, or a submission fails), the Domain clears `maintenance_requested` in the same transaction as the `Error` transition, and deletes stored access tokens when the request carried its own SOT JSON. Device requests carrying the initiator `nvlink-domain-{id}` are abandoned by their controllers once the Domain is outside `Maintenance`. The Domain stays in `Error` until a new `OnDemandRackMaintenance` call is accepted.

### Restarting a compute stuck in `FailedFirmwareUpgrade`

A compute tray whose host firmware upgrade fails lands in
`M_HostReprovision::FailedFirmwareUpgrade`. From there it retries
automatically, bounded by `MAX_FIRMWARE_UPGRADE_RETRIES` and
`host_firmware_upgrade_retry_interval`.

When Domain firmware maintenance targets such a machine, it posts a fresh
host reprovisioning request with `trigger_host_reprovisioning_request`, which
overwrites `host_reprovisioning_requested` with `started_at = None`. The
`FailedFirmwareUpgrade` arm in `HostUpgradeState::handle_host_reprovision`
detects a fresh request (`started_at.is_none()`) whose initiator is a rack
firmware initiator (prefix `rack-` or `nvlink-domain-`) and transitions to
`M_HostReprovision::WaitingForRackFirmwareUpgrade`, where the Domain's
firmware job drives the upgrade. It does not wait for the retry interval.

Other fresh requests do not leave `FailedFirmwareUpgrade` through this path;
the machine continues with its automatic retries.

<a id="ready-state-priority"></a>

## Request Pickup

The Domain controller evaluates, in order:

1. **Deletion** — a Domain marked deleted leaves for deletion, ending a pending request. See [Deletion](nvlink_domain.md#deletion).
1. **Termination** — only in `Maintenance`.
1. **State handler** — in `Ready` or `Error`, a pending `maintenance_requested` waits while `maintenance_credentials_pending` is set, then transitions to `Maintenance(FirmwareUpgrade(Start))` with the request's scope.

## Implementation

| Component | Location |
| :-------- | :------- |
| Scope model (`MaintenanceScope`) | `crates/api-model/src/rack.rs` |
| Domain request fields (`maintenance_requested`, `maintenance_termination_requested`, `maintenance_credentials_pending`) | `NvLinkDomainConfig` in `crates/api-model/src/nvlink_domain.rs` |
| gRPC handlers | `on_demand_rack_maintenance` and `terminate_rack_maintenance` in `crates/api-core/src/handlers/rack.rs` |
| API wiring | `crates/api-core/src/api.rs` |
| RBAC rule | `crates/api-core/src/auth/internal_rbac_rules.rs` |
| Rack to Domain resolution and request write | `nvlink_domain_for_rack` and `request_rack_maintenance_via_state_controller` in `crates/component-manager/src/component_manager.rs` |
| Request pickup | `start_requested_maintenance` in `crates/nvlink-domain-controller/src/maintenance.rs`, called from `ready.rs` and `error_state.rs` |
| Maintenance steps | `firmware.rs`, `nvos.rs`, `maintenance.rs`, `nmx.rs` in `crates/nvlink-domain-controller/src/` |
| Request cleanup on completion or failure | `finish_request` in `crates/nvlink-domain-controller/src/termination.rs` |
| Rack status projection | `with_domain_maintenance` in `crates/api-core/src/handlers/component_manager.rs` |
| Component manager firmware entry point | `update_component_firmware` in `crates/api-core/src/handlers/component_manager.rs` |
| Protobuf definitions | `crates/rpc/proto/forge.proto` |
