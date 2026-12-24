# Rack State Machine interaction with Machine, Switch, and Power Shelf

This document defines the combined state machines for **Machine** (each compute tray / managed host lifecycle), **Switch** (each NVLink switch), **Power Shelf** (each power shelf), and **Rack** (collection of machines, switches, and power shelves). The diagram below shows all four, together with the top-level states of the rack's NVLink Domain.

<Note>
In v2.5.0, the rack controller starts ingestion when enough switches are
`Ready` and runs maintenance itself. See the [v2.5 rack state machine](https://github.com/dsx-ai-factory/infra-controller/blob/release/v2.5/docs/architecture/state_machines/rackstatemachine.md).
The diagrams below describe [Domain-based rack maintenance](https://github.com/dsx-ai-factory/infra-controller/pull/10389).
</Note>

The rack state machine counts the rack's devices against its rack profile, raises rack health alerts, and observes child device failures. It does not run maintenance or validation. Firmware upgrade, NVOS update, compute power reset, and NMX-C configuration run on the rack's NVLink Domain; see the [NVLink Domain State Machine](nvlink_domain.md). For how operator maintenance requests reach the Domain, see [On-Demand Rack Maintenance](rack.md). For switch-only and power-shelf-only diagrams, see [Switch State Diagram](switch.md) and [Power Shelf State Diagram](power_shelf.md).

## Combined State Diagram (Machine, Switch, Power Shelf, Rack)

```mermaid
stateDiagram-v2
    state "Machine (each compute tray)" as Machine {
        [*] --> M_Created : site-op inserts expected machine and site explorer explores
        M_Created --> M_Ready : via intermediate ingestion states
        M_Ready --> M_Assigned : instance requested
        M_Assigned --> M_Ready : via instance creation / release
        M_Ready --> M_HostReprovision : reprovision requested
        state M_HostReprovision {
            [*] --> M_HostReprovision_CheckingFirmware
            state "CheckingFirmware" as M_HostReprovision_CheckingFirmware
            state "WaitingForRackFirmwareUpgrade" as M_HostReprovision_WaitingForRackFirmwareUpgrade
            state "FailedFirmwareUpgrade" as M_HostReprovision_FailedFirmwareUpgrade
            M_HostReprovision_CheckingFirmware --> M_HostReprovision_WaitingForRackFirmwareUpgrade : rack or Domain initiator
            M_HostReprovision_CheckingFirmware --> M_HostReprovision_FailedFirmwareUpgrade : firmware upgrade failed
            M_HostReprovision_FailedFirmwareUpgrade --> M_HostReprovision_CheckingFirmware : auto-retry
            M_HostReprovision_FailedFirmwareUpgrade --> M_HostReprovision_WaitingForRackFirmwareUpgrade : fresh rack or Domain request
        }
        M_HostReprovision --> M_Ready : Done
        M_Assigned --> M_Failed : Failure
        M_Failed --> M_ForceDeletion : Admin
        M_ForceDeletion --> [*]
    }

    state "Switch (each NVLink switch)" as Switch {
        [*] --> S_Created
        S_Created --> S_Initializing
        S_Initializing --> S_Configuring : NVOS interfaces associated
        state S_Configuring {
            [*] --> S_Configuring_ConfigureCertificate
            S_Configuring_ConfigureCertificate --> S_Configuring_RotateOsPassword
            state "RotateOsPassword" as S_Configuring_RotateOsPassword
        }
        S_Configuring_RotateOsPassword --> S_FetchInfo
        S_FetchInfo --> S_Validating
        S_Validating --> S_BomValidating
        S_BomValidating --> S_Ready
        S_Ready --> S_Maintenance : operator maintenance requested
        S_Ready --> S_ReProvisioning : Domain reprovision requested
        S_Maintenance --> S_Ready : operation complete
        state S_ReProvisioning {
            [*] --> S_ReProvisioning_Firmware
            S_ReProvisioning_Firmware --> S_ReProvisioning_NVOS
            S_ReProvisioning_NVOS --> S_ReProvisioning_NMXC
            state "WaitingForRackFirmwareUpgrade" as S_ReProvisioning_Firmware
            state "WaitingForNVOSUpgrade" as S_ReProvisioning_NVOS
            state "WaitingForNMXCConfigure" as S_ReProvisioning_NMXC
        }
        S_ReProvisioning --> S_Ready : Domain cycle complete or no longer running
        S_ReProvisioning --> S_Error : upgrade or fabric failure
        S_Ready --> S_Deleting : marked for deletion
        S_Error --> S_Deleting : marked for deletion
        S_Deleting --> [*]
    }

    state "Power Shelf (each shelf)" as PowerShelf {
        [*] --> PS_Initializing
        PS_Initializing --> PS_FetchingData
        PS_FetchingData --> PS_Configuring
        PS_Configuring --> PS_Ready
        PS_Ready --> PS_Maintenance : operator maintenance requested
        PS_Maintenance --> PS_Ready : operation complete
        PS_Ready --> PS_Deleting : marked for deletion
        PS_Deleting --> [*]
    }

    state "Rack (collection of machines, switches, power shelves)" as Rack {
        [*] --> R_Created
        R_Created --> R_Discovering : profile switch count registered
        R_Discovering --> R_Ready : profile switch count Ready
        R_Ready --> R_Error : child device in terminal failure
        R_Error --> R_Ready : no child device in terminal failure
        R_Ready --> R_Deleting : marked for deletion
        R_Error --> R_Deleting : marked for deletion
    }

    state "NVLink Domain (declared compute and switch trays)" as Domain {
        [*] --> D_Created
        D_Created --> D_Discovering : members declared
        D_Discovering --> D_Maintenance : all members discovered, member switches Ready
        D_Maintenance --> D_Ready : maintenance completed
        D_Maintenance --> D_Error : failure or operator termination
        D_Ready --> D_Maintenance : maintenance requested
        D_Error --> D_Maintenance : maintenance requested
    }

    R_Created --> S_Created : count registered switches
    R_Discovering --> S_Ready : wait for profile switch count ready
    D_Discovering --> S_Ready : wait for member switches ready
    D_Maintenance --> S_ReProvisioning : request switch reprovision
    D_Maintenance --> M_HostReprovision : request compute reprovision
```

The rack and Domain portions are summaries. The [High-Level Rack Diagram](#high-level-rack-diagram) shows every rack transition, and the [NVLink Domain State Machine](nvlink_domain.md) shows every Domain transition, including deletion and the maintenance sub-states.

---

## Rack State Machine Flow

The **Rack** state machine represents a collection of machines, switches, and power shelves. On every iteration of a rack that is not marked deleted, the controller does the following before evaluating the rack state:

1. Counts the rack's compute trays, switches, and power shelves, and reconciles the `MissingRackComponent` health alert against the rack profile counts (health report source `rack-component-inventory`). A missing or unknown rack profile leaves an existing alert unchanged.
1. Compares the firmware inventory versions that Site Explorer reports for trays of the same type, and reconciles the `RackFirmwareMismatch` health alert (health report source `rack-firmware`).
1. Records rack health metrics and a rack health history entry.

### High-Level Rack Diagram

```mermaid
stateDiagram-v2
    state "Created" as Created
    state "Discovering" as Discovering
    state "Ready" as Ready
    state "Error" as Error
    state "Deleting" as Deleting
    state "Maintenance (retired)" as Maintenance
    state "Validating (retired)" as Validating

    [*] --> Created : rack created when first child references rack_id

    Created --> Discovering : registered switches >= profile switch count
    Discovering --> Ready : Ready switches >= profile switch count

    Ready --> Error : child device in terminal failure

    Error --> Error : set of failed child devices changed
    Error --> Ready : no child device in terminal failure

    Maintenance --> Ready : next iteration
    Validating --> Ready : next iteration

    Created --> Deleting : marked deleted
    Discovering --> Deleting : marked deleted
    Ready --> Deleting : marked deleted
    Error --> Deleting : marked deleted
    Maintenance --> Deleting : marked deleted
    Validating --> Deleting : marked deleted
```

### Rack State Definitions

#### Created (R_Created)

- **Entry:** Site operator enters the expected rack; Site Explorer creates the rack entity when a machine, switch, or power shelf with the same `rack_id` is discovered.
- **Exit:** When the number of switches registered with the rack reaches the rack profile switch count, the rack moves to **Discovering**. A missing or unknown rack profile keeps the rack in `Created`.

#### Discovering (R_Discovering)

- **Entry:** From `Created`.
- **Exit:** When the number of the rack's switches in `SwitchControllerState::Ready` reaches the rack profile switch count, the rack moves to **Ready**. A missing or unknown rack profile keeps the rack in `Discovering`.

Compute and power shelf counts and readiness do not gate either transition. Their profile counts describe expected inventory for `MissingRackComponent` health alerts. The Helm chart defaults expect 16 compute trays and 9 switches in every profile. The default power shelf count is 8 for GB200, 6 for GB300, and 4 for VR profiles. `_NO_POWERSHELF` profiles expect zero power shelves. Site configuration can override these defaults. The switch count is a minimum threshold: zero allows progression without switches, and extra switches do not prevent either transition.

A rack reaching `Ready` does not start firmware updates or bring-up. Ingestion of the rack's trays runs on its NVLink Domain once every declared Domain tray is discovered and every declared switch is `Ready`; see [Discovering](nvlink_domain.md#discovering).

#### Ready (R_Ready)

- **Entry:** From `Discovering`, from `Error` when no child device remains in terminal failure, or from a retired `Maintenance` or `Validating` state.
- **Exit:** To **Error** when any switch or power shelf of the rack is in `Error`, or any machine of the rack is `Failed`. The error cause lists the failed devices.

#### Error (R_Error)

- **Entry:** From `Ready` on a child device failure.
- **Exit:**
  - To **Ready** when no switch or power shelf of the rack is in `Error` and no machine is `Failed`.
  - To **Error** with an updated cause when the set of failed devices changes.

The rack's `Error` state does not depend on maintenance. A rack left in `Error` by rack maintenance in an earlier release, including one with the retired `MaintenanceRequestRequired` recovery policy, recovers the same way.

#### Deleting (R_Deleting)

- **Entry:** From any state when the rack is marked deleted.
- **Exit:** None. The controller waits in `Deleting`; `AdminForceDeleteRack` removes the rack row.

<a id="maintenance-r_maintenance"></a>
<a id="validating-r_validating"></a>
<a id="configurenmxcluster-sub-states"></a>

#### Retired Maintenance and Validating

Rack maintenance, including NMX-C configuration, now runs on the rack's NVLink Domain; see [Maintenance](nvlink_domain.md#maintenance) and [ConfigureNmxCluster sub-states](nvlink_domain.md#configurenmxcluster-sub-states).

`Maintenance` and `Validating` remain in `RackState` only so persisted racks decode. On its next iteration, a rack in either state transitions to **Ready**. In the same transaction it:

- consumes a pending `maintenance_termination_requested` flag when the rack is in `Maintenance`;
- clears `maintenance_requested` and `ingestion_in_progress`.

The rack controller does not withdraw device requests that the retired rack workflow posted. Each machine, switch, and power shelf controller aborts a reprovisioning request whose initiator is a rack (prefix `rack-`) once that rack is outside `Maintenance`. A rack reaching `Ready` this way does not mean validation ran.

### Rack Transition Table

| Current state | Condition | Next state |
| :------------ | :-------- | :--------- |
| Any | Rack marked deleted | `Deleting` |
| `Created` | Rack profile missing or unknown | `Created` (wait) |
| `Created` | Registered switches below the profile switch count | `Created` (wait) |
| `Created` | Registered switches at or above the profile switch count | `Discovering` |
| `Discovering` | Rack profile missing or unknown | `Discovering` (wait) |
| `Discovering` | `Ready` switches below the profile switch count | `Discovering` (wait) |
| `Discovering` | `Ready` switches at or above the profile switch count | `Ready` |
| `Ready` | A switch or power shelf is in `Error`, or a machine is `Failed` | `Error` |
| `Ready` | Otherwise | `Ready` (wait) |
| `Error` | No child device in terminal failure | `Ready` |
| `Error` | The set of failed child devices changed | `Error` with the new cause |
| `Error` | Otherwise | `Error` (wait) |
| `Maintenance` or `Validating` | Next iteration | `Ready` |
| `Deleting` | Always | `Deleting` (wait) |

---

<a id="switch-interaction-with-rack"></a>
<a id="machine-interaction-with-rack"></a>
<a id="power-shelf-interaction-with-rack"></a>

## Child Device Interaction with Rack

The rack observes its child devices; it posts no requests to them. Device reprovisioning during maintenance is driven by the rack's NVLink Domain; see [Device interaction](nvlink_domain.md#device-interaction).

| Rack state | Switch | Machine | Power shelf |
| :--------- | :----- | :------ | :---------- |
| R_Created | Registered switches are counted against the profile switch count. | Counted for the `MissingRackComponent` alert only. | Counted for the `MissingRackComponent` alert only. |
| R_Discovering | Switches in `Ready` are counted against the profile switch count. | Count and readiness do not gate the transition. | Count and readiness do not gate the transition. |
| R_Ready | A switch in `Error` moves the rack to `Error`. | A `Failed` machine moves the rack to `Error`. | A power shelf in `Error` moves the rack to `Error`. |
| R_Error | Must leave `Error` before the rack returns to `Ready`. | Must leave `Failed` before the rack returns to `Ready`. | Must leave `Error` before the rack returns to `Ready`. |

These dependencies are shown in the [Combined State Diagram](#combined-state-diagram-machine-switch-power-shelf-rack).

### Switch State Machine Flow (summary)

The **Switch** state machine runs on each switch. The lifecycle runs from creation through initialization, certificate configuration, password rotation, slot/tray fetch, validation, BOM validation, and `Ready`. From `Ready` a switch can enter operator `Maintenance`, Domain-driven `ReProvisioning`, `Deleting`, or `Error`.

Bring-up flow:

```text
Created -> Initializing -> Configuring -> FetchInfo -> Validating -> BomValidating -> Ready
```

Domain reprovisioning flow (a sub-state is skipped when the request does not select its activity):

```text
Ready -> ReProvisioning(WaitingForRackFirmwareUpgrade
                      -> WaitingForNVOSUpgrade
                      -> WaitingForNMXCConfigure) -> Ready
```

See [Switch State Diagram](switch.md) for the full switch FSM and [Power Shelf State Diagram](power_shelf.md) for the power-shelf FSM.

### Recovering from M_HostReprovision::FailedFirmwareUpgrade

See [Restarting a compute stuck in `FailedFirmwareUpgrade`](rack.md#restarting-a-compute-stuck-in-failedfirmwareupgrade).

### Tray Replacement (External Event)

The rack no longer re-enters discovery when a tray is replaced. The replacement tray goes through its own state machine, and Domain membership follows the tray discovered at the declared position; see [NVLink Domain State Machine](nvlink_domain.md).

### How the data is organized

A **rack** is the top-level entity. Every **machine** (compute tray), every **switch**, and every **power shelf** belongs to exactly one rack.

- Each rack has a unique identifier (the rack ID).
- Each child device stores the rack ID of the rack it belongs to.
- An NVLink Domain declares compute and switch tray positions in the racks of one rack group. Power shelves are not Domain members.

When a site operator enters an expected rack (with a rack ID and rack type), Site Explorer creates the rack entity as soon as it discovers machines, switches, or power shelves that share the same rack ID.

## Implementation

- **Rack state type**: `RackState` in `crates/api-model/src/rack.rs`.
- **Rack handlers**: `crates/rack-controller/src/`. `handler.rs` dispatches states and returns retired states to `Ready` (`leave_retired_workflow`); `component_inventory.rs` and `firmware_health.rs` build the rack health alerts.
- **Switch state type**: `SwitchControllerState` in `crates/api-model/src/switch/mod.rs`.
- **Switch handlers**: `crates/switch-controller/src/`.
- **NVLink Domain maintenance**: [NVLink Domain State Machine](nvlink_domain.md).
- **On-demand maintenance API**: [On-Demand Rack Maintenance](rack.md).
