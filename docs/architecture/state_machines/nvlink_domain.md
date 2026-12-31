# NVLink Domain State Machine

An **NVLink Domain** declares a set of compute and switch tray positions in the racks of one rack group. Each position is a rack index within the rack group, a slot index, and a component type (`Compute` or `Switch`). Power shelves are not Domain members.

<Note>
In v2.5.0, you declare Domains explicitly. After discovery, the Domain
controller enters `Maintenance` and waits. A Domain that enters `Deleting`
waits for teardown. The maintenance workflow below requires
[Domain-based rack maintenance](https://github.com/dsx-ai-factory/infra-controller/pull/10389).
For v2.5.0 rack operations, see the [rack controller](https://github.com/dsx-ai-factory/infra-controller/blob/release/v2.5/docs/architecture/state_machines/rack.md).
</Note>

The NVLink Domain state machine ingests the Domain's trays and runs rack maintenance: firmware upgrade, NVOS update, compute-host power reset, and NMX-C cluster configuration. Operator maintenance requests are addressed by rack ID and written onto the rack's Domain; see [On-Demand Rack Maintenance](rack.md). The rack state machine itself only counts devices and raises rack health alerts; see [Rack State Machine](rackstatemachine.md).

## States

| State | Description |
| :---- | :---------- |
| `Created` | Domain declared. A Core-managed default Domain derives its members here. |
| `Discovering` | Waits until every declared position has a discovered tray and every declared switch is `Ready`. |
| `Maintenance` | Runs the maintenance sub-states, both for first-time ingestion and for requested maintenance. |
| `Ready` | Ingestion or maintenance completed. Waits for a maintenance request. |
| `Error` | Maintenance failed or was terminated. Waits for a maintenance request. |
| `Deleting` | Deletion requested after hardware work may have started. |
| `Validating` | Retired. A Domain persisted in this state moves to `Ready` without running validation. |

## State Diagram

```mermaid
stateDiagram-v2
    state "Created" as Created
    state "Discovering" as Discovering
    state "Maintenance" as Maintenance
    state "Ready" as Ready
    state "Error" as Error
    state "Deleting" as Deleting
    state "Validating (retired)" as Validating

    [*] --> Created : Domain declared or default Domain created

    Created --> Discovering : members declared or derived
    Discovering --> Maintenance : all members discovered, declared switches Ready

    Maintenance --> Ready : Completed
    Maintenance --> Error : step failure or operator termination
    Ready --> Maintenance : maintenance requested, tokens stored
    Error --> Maintenance : maintenance requested, tokens stored
    Validating --> Ready : next iteration

    Created --> [*] : deletion requested
    Discovering --> [*] : deletion requested
    Maintenance --> Deleting : deletion requested, requests withdrawn
    Ready --> Deleting : deletion requested
    Error --> Deleting : deletion requested
    Validating --> Deleting : deletion requested
    Deleting --> [*] : Domain row removed
```

## Transition Table

The controller evaluates deletion first, then operator termination, then the current state.

| Current state | Condition | Result | Handler |
| :------------ | :-------- | :----- | :------ |
| `Created` or `Discovering` | Domain marked deleted | Domain row removed | `handler.rs` (`delete_pre_hardware`) |
| Any other state except `Deleting` | Domain marked deleted | `Deleting`; from `Maintenance`, device requests are withdrawn first | `handler.rs`, `termination.rs` (`withdraw`) |
| `Maintenance` | `maintenance_termination_requested` is set | `Error`, after withdrawing device requests | `termination.rs` (`terminate`) |
| `Created` | Not managed and no declared members | `Created` (wait) | `created.rs` |
| `Created` | Managed, no members yet, rack group missing or members not derivable | `Created` (controller error; retried) | `created.rs` |
| `Created` | Managed, rack group has no compute or switch members | `Created` (wait) | `created.rs` |
| `Created` | Members declared, or derived and claimed | `Discovering` | `created.rs` |
| `Discovering` | No members, or a declared position has no discovered tray | `Discovering` (wait) | `discovering.rs` |
| `Discovering` | A declared switch is not `Ready` | `Discovering` (wait) | `discovering.rs` |
| `Discovering` | Every position discovered and every declared switch `Ready` | `Maintenance(FirmwareUpgrade(Start))` | `discovering.rs` |
| `Maintenance` | Sub-state outcome | See [Maintenance](#maintenance) | `maintenance.rs`, `firmware.rs`, `nvos.rs`, `nmx.rs` |
| `Maintenance(Completed)` | Always | `Ready` | `maintenance.rs` |
| `Ready` or `Error` | `maintenance_requested` set and `maintenance_credentials_pending` set | Same state (wait) | `maintenance.rs` (`start_requested_maintenance`) |
| `Ready` or `Error` | `maintenance_requested` set and tokens stored | `Maintenance(FirmwareUpgrade(Start))` | `ready.rs`, `error_state.rs` |
| `Ready` or `Error` | No request | Same state (wait) | `ready.rs`, `error_state.rs` |
| `Validating` | Always | `Ready` | `validating.rs` |
| `Deleting` | Always | Domain row removed | `deleting.rs` |

Compute-tray readiness does not gate `Discovering`, because compute readiness can depend on fabric bring-up. Ambiguous inventory at a declared position, or a rack index outside the rack group, fails the iteration and is retried.

## Created

A Domain declared through the API is created with its member positions. A Core-managed default Domain (see [Default Domains](#default-domains)) is created without members and with `managed = true`. In `Created`, a managed Domain derives its members from the expected rack group's declared rack-unit positions and claims them. In each rack, the lowest compute position becomes slot 1; power shelves are skipped.

## Discovering

The Domain resolves each declared position against actual inventory by rack and slot number. It waits until every position has a discovered tray and every declared switch is in `SwitchControllerState::Ready`, then enters `Maintenance` at `FirmwareUpgrade(Start)` with no maintenance request. This is first-time ingestion.

## Maintenance

### Maintenance scope

Each maintenance step reads the Domain's `maintenance_requested` scope. Ingestion has no request and uses the default scope: every Domain member and every activity except `PowerSequence`. A requested scope behaves as follows.

- **Activities:** An empty activity list selects firmware upgrade, NVOS update, and NMX-C configuration. `PowerSequence` runs only when selected explicitly. Selected activities always run in firmware upgrade, NVOS update, power sequence, NMX-C configuration order.
- **Devices:** When `machine_ids`, `switch_ids`, and `power_shelf_ids` are all empty, firmware and NVOS cover every declared compute and switch member in every member rack of the Domain. Otherwise they cover only the listed devices, which all belong to the rack the request was made through (`requested_rack_id`).
- **Power shelves:** Firmware covers the power shelves of a member rack only when that rack also has a compute or switch target. A full scope includes every shelf in such a rack; a device scope includes only listed shelves.

### Maintenance sub-states

```mermaid
stateDiagram-v2
    [*] --> FirmwareUpgrade
    FirmwareUpgrade --> NVOSUpdate : firmware done or skipped, NVOS selected
    FirmwareUpgrade --> PowerSequence : firmware done or skipped, NVOS not selected, power selected
    FirmwareUpgrade --> ConfigureNmxCluster : firmware done or skipped, NVOS and power not selected, NMX-C selected
    FirmwareUpgrade --> Completed : firmware done or skipped, nothing else selected
    NVOSUpdate --> PowerSequence : ingestion NVOS updated at least one switch, or power selected
    NVOSUpdate --> ConfigureNmxCluster : no power sequence, NMX-C selected
    NVOSUpdate --> Completed : no power sequence, NMX-C not selected
    PowerSequence --> ConfigureNmxCluster : batch rebooted, NMX-C selected
    PowerSequence --> Completed : batch rebooted, NMX-C not selected
    ConfigureNmxCluster --> Completed : configured or skipped
    Completed --> [*] : Domain Ready
    FirmwareUpgrade --> Error
    NVOSUpdate --> Error
    PowerSequence --> Error
    ConfigureNmxCluster --> Error
```

Maintenance runs the selected activities in order and proceeds to `Completed` after the last selected activity. It skips `ConfigureNmxCluster` when the request does not select NMX-C configuration.

| Sub-state | Description |
| :-------- | :---------- |
| `FirmwareUpgrade(Start / WaitForComplete)` | Submits one backend firmware job per member rack, posts device reprovisioning requests, and waits for every device controller to finish. |
| `NVOSUpdate(Start / WaitForComplete)` | Submits one backend NVOS image job per member rack with switch targets, then recovers each switch's NVOS admin password. |
| `PowerSequence(PowerReset)` | Gracefully reboots every declared compute member and waits for each to report a newer reboot. |
| `ConfigureNmxCluster(...)` | Rotates switch certificates, submits the RMS ScaleUpFabricManager job, persists the primary switch, and optionally binds nmx-telemetry. |
| `Completed` | Transitions the Domain to `Ready`. |

Firmware, NVOS, and NMX-C steps call their backends before locking the Domain row, then lock it to persist results. A controller restart resumes from the persisted sub-state and the persisted per-rack jobs.

### FirmwareUpgrade

`Start`:

1. Waits while any declared position has no discovered tray.
1. Selects one firmware source for every member rack with compute or switch targets. The Domain profile is the rack profile of the Domain's member rack at the lowest rack group index.

   - With SOT JSON in the request's `FirmwareUpgrade` activity, uses that JSON. The Domain enters `Error` if its profile is unknown.
   - Without request JSON, uses the profile's `firmware_object`. If the profile or its firmware object is missing, skips this step.
   - If the fetch fails or the document is not a JSON object, retries on a later iteration.

1. If no rack has a source, skips to the next selected step.
1. Enters `Error` when any targeted compute host has desired power state `Off`, or when no rack firmware backend is configured.
1. For request JSON, loads the access token stored for every source rack; a missing token enters `Error` before any job is submitted. Device inventory for every rack is loaded before submitting; a load failure is retried.
1. Submits one job per rack. If a submission fails, the rack's job is recorded as failed and no further racks are submitted. If no rack was submitted, the Domain enters `Error`.
1. For every submitted rack, posts a host reprovisioning request on each targeted compute host, a reprovisioning request carrying the requested activities on each targeted switch and power shelf, and clears their previous firmware statuses. All requests use the initiator `nvlink-domain-{id}`. The jobs are persisted with the transition to `WaitForComplete`.

`WaitForComplete` polls each rack job and copies each device's result onto the device, where its controller reads it to leave `WaitingForRackFirmwareUpgrade`. Power shelves that the backend does not report are marked completed. The step then classifies each device by its own controller state:

| Device | Waiting | Failed | Finished |
| :----- | :------ | :----- | :------- |
| Compute host | `HostReprovision::WaitingForRackFirmwareUpgrade`, or request not yet picked up | `HostReprovision::FailedFirmwareUpgrade` or `Failed` | Any later `HostReprovision` sub-state, or no request |
| Switch | `ReProvisioning::WaitingForRackFirmwareUpgrade`, or `Ready` with a pending request | `Error` | `WaitingForNVOSUpgrade`, `WaitingForNMXCConfigure`, or otherwise |
| Power shelf | `ReProvisioning::WaitingForRackFirmwareUpgrade`, or `Ready` with a pending request | `Error` | Otherwise |

A device that its rack job reports as failed is failed regardless of its controller state. A targeted compute host that is `Ready` with this Domain's request and desired power state `Off` has its request cleared and is recorded as failed in its rack's job.

| Condition | Result |
| :-------- | :----- |
| No job recorded, or a declared position has no discovered tray | Wait |
| No rack firmware backend configured | `Error` |
| Backend poll fails | Iteration fails and is retried |
| Any device is waiting | Wait, persisting polled jobs |
| No device waiting and any device failed | Each rack job is settled from its own devices; `Error` listing the failed devices |
| No device failed, but a rack submission failed | `Error` naming the racks |
| All devices finished | Next selected step |

### NVOSUpdate

`Start`:

1. A device scope without switch IDs skips to the next selected step. Waits while any declared position has no discovered tray.
1. Selects the source for member racks with switch targets as for firmware, using SOT JSON from the request's `NvosUpdate` activity or the Domain profile's `firmware_object`. Without a source, skips to the next selected step, unless a targeted switch is in `ReProvisioning::WaitingForNVOSUpgrade` with this Domain's request; then the Domain enters `Error`.
1. Enters `Error` when no NVOS backend is configured, a stored access token is missing for request JSON, or the Domain profile does not define how to identify switch nodes. Implicit sources use the access token `NOAUTH`. A targeted switch without an NVOS endpoint or credentials fails the iteration and is retried.
1. Submits one job per rack and clears the targeted switches' NVOS statuses. A transient failure before any rack is accepted is retried. Any other submission failure records the rack's job as failed and stops further submissions. If no rack was accepted, the Domain enters `Error`; otherwise it transitions to `WaitForComplete`.

`WaitForComplete` polls each rack job and writes each switch's NVOS status. When every image in a rack job is terminal, the step starts NVOS admin password recovery for each switch with the switch's desired NVOS credentials and polls it. A missing or unknown Domain profile records recovery as failed for the switches.

| Condition | Result |
| :-------- | :----- |
| No job recorded | Wait |
| No NVOS backend configured | `Error` |
| A poll or recovery submission fails transiently | Wait, persisting progress; retried |
| An image is not terminal | Wait |
| Password recovery is not settled on every switch | Wait |
| Any password recovery failed | `Error` |
| Any image failed | `Error` listing the failed switches |
| A rack submission failed | `Error` naming the racks |
| Success during ingestion with at least one switch | `PowerSequence(PowerReset)` |
| Success otherwise | Next selected step |

A switch whose NVOS update or password recovery fails is recorded with a `Failed` NVOS status; its controller then leaves `WaitingForNVOSUpgrade` for `Error`.

### PowerSequence

`PowerSequence(PowerReset)` runs during ingestion after an NVOS update succeeded on at least one switch, and during requested maintenance only when `PowerSequence` is selected. It targets every declared compute member of the Domain, regardless of device scope.

Without a saved batch (`restart_machine_ids` absent):

1. Waits while any declared compute position has no discovered tray.
1. Enters `Error` when any target has desired power state `Off`.
1. Claims every target by queuing a `Reboot` machine-maintenance request with the initiator `nvlink-domain-{id}`. A host that cannot accept maintenance, already has a maintenance request, or has an instance blocks the batch: no claim is kept and the step waits.
1. Persists the claimed host IDs as the saved batch.

With a saved batch:

| Condition | Result |
| :-------- | :----- |
| A saved target no longer exists | Wait |
| A target's request was replaced by another initiator or a non-restart operation | `Error` |
| A target still has a request, or has not reported a reboot after the batch was saved | Wait |
| Every target's request is cleared and each reported a newer reboot | Next selected step |

The machine controller performs `Reboot` as a graceful restart. Hosts do not need to reach `Ready`, and the reboot timestamp does not prove that this request caused the reboot. The batch has no timeout. Persisted `PoweringOn` and `PoweringOff` values are placeholders that no handler enters: `PoweringOn` completes maintenance and `PoweringOff` waits.

### ConfigureNmxCluster sub-states

Every `ConfigureNmxCluster` sub-state first checks the following, in order:

| Condition | Result |
| :-------- | :----- |
| NMX-C configuration not selected, or a device scope without switch IDs | `Completed` |
| A declared position has no discovered tray | Wait |
| The Domain has no member switches | `Completed` |
| Member switches span more than one rack | `Error`; NMX-C configuration supports Domains whose switches are in one rack |
| Component Manager is not configured | `Error` |
| A retired sub-state (`ConfigureCertificates`, `DisableScaleUpFabricState`, `ConfigureScaleUpFabricManager`, `WaitForFabricStatus`) is persisted | `Error` |

The remaining steps operate on every switch in that rack's inventory.

```mermaid
stateDiagram-v2
    [*] --> Start
    Start --> Start : retryable endpoint or credential load, or rejected before dispatch
    Start --> WaitForSwitchCertificateJob : certificate batch accepted
    Start --> Completed : rack has no switches
    Start --> Error : invalid endpoint, profile, topology, or submission
    WaitForSwitchCertificateJob --> WaitForSwitchCertificateJob : running, poll error, inventory or submission retry
    WaitForSwitchCertificateJob --> WaitForScaleUpFabricManagerJob : certificates complete, V2 accepted
    WaitForSwitchCertificateJob --> Completed : rack has no switches
    WaitForSwitchCertificateJob --> Error : job missing or failed, or V2 cannot be submitted
    WaitForScaleUpFabricManagerJob --> WaitForScaleUpFabricManagerJob : pending, poll or verification retry, or lost job resubmitted
    WaitForScaleUpFabricManagerJob --> Completed : verified, telemetry not selected
    WaitForScaleUpFabricManagerJob --> WaitForPrimarySwitchCertificateJob : verified, telemetry batch accepted
    WaitForScaleUpFabricManagerJob --> Error : V2 failed or invalid, unsupported, or verification or telemetry submission failed
    WaitForPrimarySwitchCertificateJob --> WaitForPrimarySwitchCertificateJob : running or poll error
    WaitForPrimarySwitchCertificateJob --> Completed : primary certificate job complete
    WaitForPrimarySwitchCertificateJob --> Error : job missing or failed
```

`Start` submits one `ConfigureSwitchCertificate` request containing every switch in the rack. The request always binds `nvue_api` and also binds the gNMI telemetry interface (`scale_up_fabric_telemetry_interface`) when that service is listed explicitly in `[switch_state_controller].switch_mtls_services`. After that job completes, the Domain submits the RMS ScaleUpFabricManager V2 request for the rack's complete switch inventory and `rack_hardware_topology`. RMS selects the primary, reconciles the fabric, and binds NMX-C to the current NVUE material. After the V2 job completes, the Domain persists each switch's Fabric Manager status and the RMS-selected primary switch. When `scale_up_fabric_telemetry` is in the effective service list (an empty `switch_mtls_services` list selects every service), it submits a certificate request for that primary. Each submitted RMS job ID is persisted in the sub-state while the Domain polls it.

In the table, "retry" means the iteration fails and the next iteration repeats it from the same sub-state; "wait" keeps the sub-state.

| Current sub-state | Condition | Result |
| :---------------- | :-------- | :----- |
| `Start` | Endpoint candidates or NVOS credentials cannot be loaded | Retry. |
| `Start` | A switch lacks its BMC MAC, a usable NVOS endpoint, or NVOS credentials | `Error`. |
| `Start` | The rack inventory has no switches | `Completed`. |
| `Start` | Domain profile is missing or unknown, or lacks `rack_hardware_topology` | `Error` before submitting certificates. |
| `Start` | Certificate submission is rejected before dispatch | Retry, because RMS did not receive the request. |
| `Start` | Certificate submission fails after dispatch | `Error` without resubmitting. A returned RMS job ID is included in the cause. |
| `Start` | RMS accepts the certificate batch | `WaitForSwitchCertificateJob(job_id)`. |
| `WaitForSwitchCertificateJob` | RMS cannot find the job | `Error` without resubmitting the certificate batch. |
| `WaitForSwitchCertificateJob` | Polling fails, or the job is `Started` or `InProgress` | Wait. |
| `WaitForSwitchCertificateJob` | Job is `Failed` | `Error`. |
| `WaitForSwitchCertificateJob` | Job is `Completed` | Submit RMS V2: an incomplete switch inventory retries; no switches completes; invalid inventory, profile, topology, or endpoints, or an unsupported backend, enter `Error`; any other submission error waits; acceptance persists `WaitForScaleUpFabricManagerJob(job_id)`. |
| `WaitForScaleUpFabricManagerJob` | Polling reports the backend unsupported | `Error`. |
| `WaitForScaleUpFabricManagerJob` | Polling fails otherwise, or the job is pending | Wait. |
| `WaitForScaleUpFabricManagerJob` | RMS no longer has the job | Resubmit the idempotent V2 desired state, with the outcomes above. |
| `WaitForScaleUpFabricManagerJob` | Job is `Failed` or reports an invalid execution state | `Error`. |
| `WaitForScaleUpFabricManagerJob` | Job is `Completed` | Verify: read fabric and Fabric Manager status. An incomplete inventory retries; a status read error or an undetermined primary waits; invalid inventory, profile, or endpoints, an unsupported backend, or a failed status persist enters `Error`. Then persist the statuses and primary. |
| `WaitForScaleUpFabricManagerJob` | Verified, nmx-telemetry not in the effective service list | `Completed`. |
| `WaitForScaleUpFabricManagerJob` | Verified, nmx-telemetry selected | Submit the primary-only certificate batch: an endpoint load failure or a rejection before dispatch retries; a missing or invalid endpoint, or any other submission error, enters `Error`; acceptance persists `WaitForPrimarySwitchCertificateJob(job_id)`. |
| `WaitForPrimarySwitchCertificateJob` | Polling fails, or the job is `Started` or `InProgress` | Wait. |
| `WaitForPrimarySwitchCertificateJob` | RMS cannot find the job, or the job is `Failed` | `Error` without resubmitting. |
| `WaitForPrimarySwitchCertificateJob` | Job is `Completed` | `Completed`. |

The RMS V2 deployment must rebind NMX-C on every run, including when its existing Hello check succeeds; otherwise a rotation can leave NMX-C on the old certificate.

### Completed

`Completed` transitions the Domain to `Ready`. No validation runs.

### Ending a request

When the Domain leaves `Maintenance`, enters `Error`, or enters `Deleting`, the controller clears `maintenance_requested`, `maintenance_termination_requested`, and `maintenance_credentials_pending` in the same transaction as the transition. When the request carried its own SOT JSON, it also deletes the access token stored for each member rack; a failed deletion is logged. A new request is required to run maintenance again.

## Ready

`Ready` waits for a maintenance request. When `maintenance_requested` is set, the Domain waits while `maintenance_credentials_pending` is set, then enters `Maintenance` at `FirmwareUpgrade(Start)`. There is no other check in `Ready`; deletion is evaluated before it.

## Error

A Domain enters `Error` from any maintenance step failure, or when an operator terminates maintenance. The cause is persisted in the state. The Domain stays in `Error` until a maintenance request is accepted, which the request API allows from `Error` for operator recovery. It then starts maintenance in the same way as from `Ready`.

Device requests carrying the initiator `nvlink-domain-{id}` are abandoned by their own controllers once the Domain is outside `Maintenance`, is marked deleted, or no longer exists: a compute host in `HostReprovision` returns to `Ready` (or `Assigned` with instance state `Ready`), and a switch or power shelf in `ReProvisioning` returns to `Ready`, each clearing its request.

## Termination

`TerminateRackMaintenance` resolves the rack's Domain, accepts the request only while the Domain is in `Maintenance`, sets `maintenance_termination_requested`, and deletes the access tokens stored for the member racks. On its next iteration, the Domain:

1. Clears the requests with its initiator from compute hosts, switches, and power shelves that have not left `Ready`. Devices that already started keep their request and abandon it once they observe the Domain outside `Maintenance`.
1. In `FirmwareUpgrade`, clears the firmware statuses of those devices; in `WaitForComplete`, marks each non-terminal rack job failed. In `NVOSUpdate`, clears those switches' NVOS statuses; in `WaitForComplete`, marks each non-terminal rack job failed. In `PowerSequence` with a saved batch, cancels each saved restart request that no host has claimed.
1. Transitions to `Error` with a cause naming the sub-state it was terminated in.

Termination does not cancel submitted backend jobs or wait for them to finish. Check the state of any running backend job before you submit a new maintenance request.

## Deletion

Deletion intent is evaluated before any other check. A Domain marked deleted in `Created` or `Discovering` is removed immediately. From any other state it transitions to `Deleting`; from `Maintenance`, it first withdraws device requests as described in [Termination](#termination) steps 1 and 2. Core does not cancel submitted backend jobs or wait for them to finish. `Deleting` removes the Domain row and its members, releasing their positions. A Domain created afterwards for the same racks, including a default Domain from `managed_domain`, can submit new backend jobs while the earlier ones still run. Before any replacement Domain, default or declared, can start on those racks, let the running backend jobs finish. Disabling `managed_domain` only stops Core from creating the default Domain.

## Retired Validating

Domains do not validate. A Domain persisted in `Validating` transitions to `Ready` on its next iteration.

## Default Domains

Automatic creation requires [default Domain reconciliation](https://github.com/dsx-ai-factory/infra-controller/pull/9682).
In v2.5.0, use the [Admin CLI to declare a Domain](../../provisioning/expected-inventory.md#nvlink-domain-declarations).

When the top-level `managed_domain` setting is enabled, a background task in `nico-api` periodically creates a default Domain for every expected rack group that has no Domain. It runs at the NVLink Domain state controller's iteration interval. The default Domain:

- uses the rack group ID as its Domain ID and the rack group's name, if any, as its name;
- is created with `managed = true` and no members, and derives its members in `Created`;
- is not created for a rack group without compute or switch members, or whose members cannot be derived; later passes retry.

After a rack group's last Domain is deleted, a later pass creates a new default Domain. See [Managed Domain creation](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#managed-domain-creation) for the setting.

## Device Interaction

| Domain sub-state | Effect on devices |
| :--------------- | :---------------- |
| `Discovering` | Waits for every declared tray to be discovered and every declared switch to reach `Ready`. |
| `FirmwareUpgrade` | Posts host reprovisioning requests on compute hosts and reprovisioning requests on switches and power shelves, then copies backend per-device results to each device's firmware status. Hosts enter `HostReprovision::WaitingForRackFirmwareUpgrade`; switches and shelves enter `ReProvisioning::WaitingForRackFirmwareUpgrade`. |
| `NVOSUpdate` | Writes each targeted switch's NVOS status, which its controller reads in `ReProvisioning::WaitingForNVOSUpgrade`. |
| `PowerSequence` | Queues `Reboot` machine-maintenance requests on every declared compute host. |
| `ConfigureNmxCluster` | Persists each rack switch's Fabric Manager status and the rack's primary switch, which switch controllers read in `ReProvisioning::WaitingForNMXCConfigure`. |
| Outside `Maintenance` | Devices abandon requests carrying this Domain's initiator. |

The machine, switch, and power shelf controllers treat requests whose initiator begins with `rack-` or `nvlink-domain-` as rack firmware requests. For how a compute host stuck in `FailedFirmwareUpgrade` is restarted by a new request, see [Restarting a compute stuck in FailedFirmwareUpgrade](rack.md#restarting-a-compute-stuck-in-failedfirmwareupgrade).

### Power shelf participation

Power-shelf controller participation in rack firmware reprovisioning requests is controlled by `power_shelf_state_controller.rack_firmware_reprovisioning_enabled`, which defaults to `false`. The `nico-api` Helm chart exposes the same default through `powerShelfStateController.rackFirmwareReprovisioningEnabled`. Enable it with the following chart values.

```yaml
powerShelfStateController:
  rackFirmwareReprovisioningEnabled: true
```

A complete `configFiles.nicoApiConfig` override takes precedence over this chart value. When the flag is disabled, the shelf controller logs a warning, clears the request, and records the request's timestamp and the skip reason in the shelf's `rack_firmware_reprovisioning_skip` column, separate from its observed status. A replaced request is left pending rather than recorded as skipped. `FindPowerShelves` exposes this record as `status.rack_firmware_reprovisioning_skip`, with `requested_at` and `reason`. Power polling and idle controller iterations preserve the record. It is cleared when a subsequent enabled request is admitted. Enabling the flag applies to subsequent requests; a previously skipped request requires a new maintenance request. A skipped shelf does not block Domain firmware completion, so a completed maintenance can coexist with a recorded shelf skip.

## Rack Status Projection

Component Manager firmware status reads (`GetComponentFirmwareStatus` and `GetComponentFirmwareDetails`) report each rack with its Domain's maintenance. For a rack that exactly one Domain declares positions in, the rack's reported state is the Domain's state, and its firmware and NVOS jobs are the Domain's jobs for that rack. The Domain's pending request is reported on a rack only when it applies to that rack: a full scope applies to every member rack, and a device scope only to its `requested_rack_id`. A rack in no Domain, or in several, reports no pending request.

## Implementation

| Component | Location |
| :-------- | :------- |
| Domain state and config types | `NvLinkDomainState`, `NvLinkDomainConfig` in `crates/api-model/src/nvlink_domain.rs` |
| Maintenance sub-state and scope types | `RackMaintenanceState`, `ConfigureNmxClusterState`, `MaintenanceScope` in `crates/api-model/src/rack.rs` |
| State dispatch, deletion, and termination order | `crates/nvlink-domain-controller/src/handler.rs` |
| Per-state handlers | `created.rs`, `discovering.rs`, `ready.rs`, `error_state.rs`, `validating.rs`, `deleting.rs` in `crates/nvlink-domain-controller/src/` |
| Maintenance steps | `maintenance.rs` (power sequence, activity order), `firmware.rs`, `nvos.rs`, `nmx.rs`, `fabric_manager.rs` in `crates/nvlink-domain-controller/src/` |
| Termination, withdrawal, and request cleanup | `terminate`, `withdraw`, `finish_request` in `crates/nvlink-domain-controller/src/termination.rs` |
| Default Domains | `reconcile_default_domains` in `crates/nvlink-domain-controller/src/reconcile.rs` |
| Device abandonment check | `maintenance_initiator_failed` in `crates/api-db/src/nvlink_domain/lifecycle.rs` |
