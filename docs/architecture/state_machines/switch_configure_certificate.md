# Switch Certificate Configuration (ConfigureCertificate)

This document describes how the switch state controller configures switch TLS
certificates during the **Configuring** phase. The handler delegates device
operations to **Component Manager (CM)**, which in turn calls **Rack Manager
Service (RMS)** asynchronously and polls job status until completion.

Before switch creation, pre-ingestion also
[configures switch certificates](../../operations/firmware-updates/pre-ingestion.md#switch-certificates-before-firmware)
after initial NVOS password rotation and before firmware checks. That stage
has its own persisted jobs and recovery rules; the post-ingestion workflow
described here remains in place. Pre-ingestion enters `Failed` if a submission
call returns an error or an empty job ID, or a successful status response reports
a failed job. Every polling error retains the saved job for retry. The
managed-switch skip and error rules below apply after switch creation.

## Goals

- Install or rotate the switch NVOS certificate as part of initial switch
  bring-up, before managed password reconciliation (`RotateOsPassword`).
  [Initial NVOS rotation](../../operations/nvos-password-rotation.md#initial-rotation-during-pre-ingestion)
  stores the working credentials during pre-ingestion, before switch creation.
- Reset existing mTLS bindings before installing certificates during initial
  bring-up, so stale client-CA trust cannot block installation.
- Keep RMS-specific protobuf and job semantics behind the CM `NvSwitchManager`
  abstraction so the state handler stays backend-agnostic (RMS, NSM, mock).
- Persist the async **job ID** in controller state so restarts can resume polling.

## Placement in the Switch FSM

`DisableMtls` and `ConfigureCertificate` are sub-states of
`SwitchControllerState::Configuring`, before `RotateOsPassword`, `FetchInfo`,
and `Validating`. Initial ingestion enters `DisableMtls` first; maintenance
`ReconfigureCertificate` does not run it.

```mermaid
stateDiagram-v2
direction TB

state Configuring {
    [*] --> DisableMtls
    state DisableMtls {
        [*] --> DisableStart
        DisableStart --> DisableWaitForComplete : job submitted
        DisableStart --> DisableStart : retryable CM start error
        DisableWaitForComplete --> DisableWaitForComplete : in progress or retryable CM poll error
    }
    DisableMtls --> ConfigureCertificate : job Completed or skipped
    state ConfigureCertificate {
        [*] --> Start
        Start --> WaitForComplete : job submitted
        Start --> Start : CM start error (retry next iteration)
        WaitForComplete --> WaitForComplete : in progress or retryable CM poll error
    }
    ConfigureCertificate --> RotateOsPassword : job Completed or skipped
    RotateOsPassword --> FetchInfo : credentials ready
}

FetchInfo --> Validating : slot and tray lookup complete

DisableMtls --> Error : job Failed, outcome unknown, or unobservable
ConfigureCertificate --> Error : job Failed or no longer observable
```

`DisableStart` and `DisableWaitForComplete` are the `Start` and
`WaitForComplete { job_id }` values of `DisableMtlsState`. Persisted states from
before `DisableMtls` existed deserialize unchanged; a switch already in
`ConfigureCertificate` continues there without running the disable step.

In `Start` and `WaitForComplete` of both `DisableMtls` and
`ConfigureCertificate`, a generic CM or transport error returns
`StateHandlerError` and leaves the switch in the same sub-state for retry on the
next handler iteration. Failures that retrying cannot resolve transition to
`Error` instead. Examples are a missing prerequisite, an unresolved endpoint, a
job that can no longer be observed, and a terminal job failure. `DisableMtls`
also moves to `Error` on an unknown submission outcome, because a retry could
submit the operation twice. The condition tables for
[`DisableMtls`](#sub-states-disablemtlsstate) and
[`ConfigureCertificate`](#sub-states-configurecertificatestate) list each case.

### Disable mTLS before certificate installation

RMS checks NVUE connectivity with its current client certificate before it
installs replacement certificates. A switch whose existing mTLS bindings trust
a different CA rejects that certificate, so the install never starts and
re-ingestion repeats the failure. Initial ingestion therefore calls RMS
`BatchDisableSwitchMtls` for the switch first, and submits
`ConfigureSwitchCertificate` only after the disable job completes. RMS removes
the bindings over SSH, which does not depend on a working NVUE endpoint.

The disable request uses the same service selection as certificate
installation, including the primary-switch filtering described below.

### Sub-states (`DisableMtlsState`)

| Sub-state | Purpose |
|-----------|---------|
| `Start` | Resolve credentials and the switch endpoint, call CM to start the RMS disable job. |
| `WaitForComplete { job_id }` | Poll CM, which reads RMS `GetJobStatus` with child jobs, until terminal. |

The disable parent job and every child job RMS declares must complete before
the state advances to `ConfigureCertificate` `Start`.

| Condition | Behavior |
|-----------|----------|
| `rack_id` is `None`, no component manager, or no services remain | Skip; advance to `ConfigureCertificate` `Start`, which skips as well. |
| Backend returns `Unsupported` (for example NSM, or RMS without the RPC) | Log a warning, skip; advance to `ConfigureCertificate` `Start`. |
| `rack_id`, a component manager, and `bmc_mac_address` are all present, and the per-switch NVOS admin credential is absent with no seed source, or its source data is invalid | Wait in `Start`; the next iteration retries after the credential is imported or corrected. This check runs before the services check, so it applies even when no services remain. |
| The credential store or database fails during that credential check | `StateHandlerError`; remain in `Start` and retry. |
| `bmc_mac_address` is `None`, or the endpoint cannot be resolved | Transition to `Error`. |
| CM returns `OperationOutcomeUnknown` on submission | Transition to `Error`; the submission is not retried. |
| CM returns `RejectedBeforeDispatch` or another error on submission | `StateHandlerError`; remain in `Start` and retry. `RejectedBeforeDispatch` establishes that RMS received nothing. |
| CM returns `NotFound`, `OperationOutcomeUnknown`, or `Unsupported` on status | Transition to `Error`; certificate configuration is not submitted. |
| CM returns another error on status | `StateHandlerError`; remain in `WaitForComplete` and retry. |
| Component manager not configured while polling | Transition to `Error` because the persisted job ID cannot be polled without a component manager; certificate configuration is not submitted. |
| RMS job is pending | Wait; poll again on the next iteration. |
| RMS job and every child it declares `Completed` | Advance to `ConfigureCertificate` `Start`. |
| RMS job (or any child) `Failed` | Transition to `Error`; certificate configuration is not submitted. |

If certificate installation fails during bring-up, the `Error` cause states
that mTLS restoration is incomplete. The cause includes this text even when the
disable step was skipped.

### Sub-states (`ConfigureCertificateState`)

| Sub-state | Purpose |
|-----------|---------|
| `Start` | Resolve the switch endpoint and call CM with `domain_name = None` to start the RMS job. |
| `WaitForComplete { job_id }` | Poll CM → RMS for job status until terminal. |

Job status values use `ConfigureSwitchCertificateState`: `Started`,
`InProgress`, `Completed`, `Failed`.

## Domain name (`domain_name`) and mTLS service selection

### Switch state controller

The switch state handler passes:

- `domain_name = None` for both bring-up and maintenance reconfiguration.
  RMS receives an unset `domain` field; rack association is enforced separately
  when deciding whether certificate configuration can run.
- `services` from `SwitchStateHandlerServices.switch_mtls_services`, sourced
  from `[switch_state_controller].switch_mtls_services` in site config. When
  omitted or empty, the default list contains all four service values. The
  switch state handler excludes `scale_up_fabric_manager` and
  `scale_up_fabric_telemetry` when the switch is not designated primary. If no
  services remain, bring-up advances without an RMS certificate job and switch
  certificate maintenance returns to Ready.

### Direct ComponentConfigureSwitchCertificate RPC

`ComponentConfigureSwitchCertificate` uses the same
`[switch_state_controller].switch_mtls_services` setting when the RPC runs
directly because switch state-controller routing is disabled or
`bypass_state_controller` is `true`. The direct path forwards the request's
`domain_name` to Component Manager.

When switch state-controller routing is enabled and
`bypass_state_controller` is `false`, the RPC queues a
`ReconfigureCertificate` maintenance operation. The switch state handler then
uses the state-controller behavior described above.

### Service list configuration

`[switch_state_controller].switch_mtls_services` controls certificate bindings
for switch pre-ingestion, switch state-controller, and direct RPC operations. Rack
`ConfigureNmxCluster` uses the effective service list for primary nmx-telemetry
and only explicitly listed gNMI for the rack-wide batch. A non-empty list
replaces the default list before role filtering. Omission or an empty list
selects all four values before filtering and includes primary nmx-telemetry,
but not rack-wide gNMI. Pre-ingestion and the switch state controller's non-primary
path omit `scale_up_fabric_manager` and `scale_up_fabric_telemetry`.

`[rack_state_controller].nmx_cluster_switch_mtls_services` is deprecated. The
field remains accepted and ignored. Before RMS V2, rack
`ConfigureNmxCluster` always binds `nvue_api` on every switch and also binds the
explicitly configured telemetry interface. RMS V2 then selects the primary,
binds NMX-C to the current NVUE material, and reconciles the fabric. NICo
follows V2 with a primary-only `scale_up_fabric_telemetry` request when selected
by the effective service list. Both NICo certificate requests pass `domain_name = None`.

The complete rack skip, retry, restart, polling, success, and error transition
contract is defined under
[ConfigureNmxCluster sub-states](rackstatemachine.md#configurenmxcluster-sub-states).

| Service value | RMS service description |
|---------------|-------------------------|
| `nvue_api` | NVUE REST API service |
| `scale_up_fabric_telemetry` | Scale-up fabric telemetry service |
| `scale_up_fabric_manager` | Scale-up fabric manager service |
| `scale_up_fabric_telemetry_interface` | Scale-up fabric telemetry interface service |

Cluster application bindings can enable cluster state on the target switch.
The target switch build must support each selected binding.

| Condition | Behavior |
|-----------|----------|
| `rack_id` is `None` | Bring-up skips certificate configuration and advances to `RotateOsPassword`. Maintenance `ReconfigureCertificate` transitions to `Error`. |
| No services remain after primary-switch filtering | Bring-up advances to `RotateOsPassword` without an RMS job. Maintenance `ReconfigureCertificate` returns to `Ready`. This is checked before the component manager check. |
| Component manager not configured | Bring-up skips certificate configuration. Maintenance `ReconfigureCertificate` transitions to `Error`. |
| Bring-up only: `rack_id`, a component manager, and `bmc_mac_address` are all present, and the per-switch NVOS admin credential is absent with no seed source, or its source data is invalid | Wait in `Start`; the next iteration retries after the credential is imported or corrected. Maintenance does not run this check. |
| Bring-up only: the credential store or database fails during that credential check | `StateHandlerError`; remain in `Start` and retry. |
| `bmc_mac_address` is `None` | Transition to `Error`. |
| Missing NVOS MAC/IP, missing NVOS admin credential (maintenance, or bring-up after the check above), or missing endpoint row | Transition to `Error` with a descriptive cause (no `0.0.0.0` placeholder). |
| CM returns error on `configure_switch_certificate` | `StateHandlerError`; remain in `Start` and retry on the next iteration. |
| CM returns `NotFound` on `get_configure_switch_certificate_job_status` | Transition to `Error` because the persisted job can no longer be observed. |
| CM returns another error on `get_configure_switch_certificate_job_status` | `StateHandlerError`; remain in `WaitForComplete` and retry on the next iteration. |
| RMS job status is `Started` or `InProgress` | Wait; poll again on the next iteration. |
| RMS job status is `Completed` | Bring-up advances to `RotateOsPassword`. Maintenance returns to `Ready`. |
| RMS job status is `Failed` | Transition to `Error` with the job error message. Bring-up's cause also states that mTLS restoration is incomplete. |
| Component manager not configured while polling | Transition to `Error` because the persisted job ID cannot be polled without a component manager. |

## Component Manager API

CM exposes single-switch submission for the switch handler, batch submission
for rack maintenance, and a shared status method:

| Method | Input | Output |
|--------|-------|--------|
| `configure_switch_certificate` | `SwitchEndpoint`, `domain_name: Option<&str>`, `services: Option<&[i32]>` | `job_id: String` |
| `batch_configure_switch_certificate` | `&[SwitchCertificateEndpoint]`, `domain_name: Option<&str>`, `services: Option<&[i32]>` | parent `job_id: String` |
| `get_configure_switch_certificate_job_status` | `job_id: &str` | `ConfigureSwitchCertificateJobStatus { state, error, failure }` |
| `batch_disable_switch_mtls` | `&[SwitchEndpoint]`, `services: &[i32]` | parent `job_id: String` |
| `get_disable_switch_mtls_job_status` | `job_id: &str` | `SwitchMtlsDisableJobStatus { state, error }` |

The single-switch `SwitchEndpoint` is built from:

- Switch BMC MAC and BMC IP (required)
- Associated NVOS machine interface MAC and IP (both required; matches power-control validation in `maintenance.rs`)
- NVOS admin credentials from the credential vault (`SwitchNvosAdmin`); endpoint
  resolution failures during `Start` transition to `Error` (they do not return
  `StateHandlerError`).

The rack-batch `SwitchCertificateEndpoint` contains the switch BMC MAC as a
persisted identity key plus the NVOS MAC, IP, hostname, and admin credentials.
Certificate preparation does not require BMC IP, credentials, or connectivity.
The subsequent V2 phase keeps its existing full-endpoint requirements.

### Backend matrix

| Backend | `configure_switch_certificate` | `get_configure_switch_certificate_job_status` |
|---------|--------------------------------|-----------------------------------------------|
| **RMS** (`RmsBackend`) | Resolve RMS node identity from DB; call RMS `configure_switch_certificate`. | Poll RMS job status and map RMS states to `ConfigureSwitchCertificateState`. |
| **Mock** | Returns a mock job ID. | Returns configured mock status. |
| **NSM** | `InvalidArgument` (not supported). | `InvalidArgument` (not supported). |

Rack-wide batch submission is implemented by the RMS backend. Other backends
return `Unsupported` through the default implementation.

`batch_disable_switch_mtls` and `get_disable_switch_mtls_job_status` are
implemented by the RMS backend. Other backends return `Unsupported` through the
default implementation. The managed switch controller skips an unsupported
submission; an unsupported status lookup transitions it to `Error`.

## RMS integration

### Identity resolution (RMS backend only)

Before configuring a single switch certificate or disabling mTLS,
`RmsBackend` looks up `switch.id` and `switch.rack_id` with
`find_rms_identities_by_macs`. It resolves BMC MACs without a managed identity
from expected-switch inventory. This fallback uses the BMC MAC as the RMS node
ID and requires an expected rack association. The rack profile comes from the
live rack if set, or from the expected rack otherwise.

`RmsBackend` then builds `rms::NodeInfo` from the `SwitchEndpoint` and resolved
identity. It sends the device info, services, and optional certificate domain
to RMS.

If neither lookup supplies a usable identity, CM returns `Internal` for
single-switch certificate configuration or `RejectedBeforeDispatch` for mTLS
disable. The managed switch handler normally skips both operations earlier
when `switch.rack_id` is unset during bring-up. Pre-ingestion requires the
expected switch's rack association before either submission.

### RMS RPCs

| RPC | Request (conceptual) | Response (conceptual) |
|-----|----------------------|-----------------------|
| `configure_switch_certificate` | Device (`NodeInfo`), optional `domain`, `services[]` | per-node `job_id`, batch status |
| `get_configure_switch_certificate_job_status` | `job_id` | RMS job state (`queued`, `running`, `completed`, `failed`, ...) |
| `batch_disable_switch_mtls` | `NodeSet` of `NodeInfo`, `services[]` | batch status, parent `job_id` |
| `get_job_status` | `job_id`, `include_child_job_states = true` | `JobStatus` list for the parent and child jobs, each with `execution_state` |

RMS job states are mapped in `map_rms_configure_switch_certificate_job_state`.
An unrecognized certificate state remains `InProgress`. An unsuccessful return
code in the initial certificate-status response maps to `NotFound`, and an
invocation error for that RPC maps to `Internal`.

If the initial response reports `Failed`, the backend also calls
`GetJobStatus` with child states to collect failure details. If that lookup
fails, the queried job is absent, or the queried job or a returned child job
has a non-terminal or unrecognized state, the backend returns `Unavailable`.
The controller retains the job ID and polls again.

The mTLS-disable path uses the last two RPCs:

- **Submission:** before the RPC, an empty endpoint or service list, or a
  failure to resolve the switch identity, hostname, or node, returns
  `RejectedBeforeDispatch` and sends nothing to RMS. The RPC must then return a
  successful batch status and a non-empty parent `job_id`. A gRPC
  `Unimplemented` status maps to `Unsupported`. Any other RPC error, a missing response, a failed batch, or an
  empty `job_id` maps to `OperationOutcomeUnknown`. A failed batch that carries a
  job ID keeps that ID in the error message for reconciliation.
- **Status:** `summarize_rms_switch_job_tree` reduces the `get_job_status`
  response to `Pending`, `Completed`, or `Failed`. `Completed` requires the
  parent and every child it declares to be `Completed`. A child that RMS has not
  yet reported keeps the job `Pending`. A failed child or parent is `Failed`,
  and the child's error is preferred. A missing parent, an unknown or unspecified
  execution state, or an RMS `NotFound` or `InvalidArgument` observation maps to
  `OperationOutcomeUnknown`, which the managed switch controller treats as failed.
  `Unimplemented` maps to `Unsupported`. Unavailability, transport errors, and
  other RMS errors surface as generic CM errors, which the switch handler
  retries.

## Sequence diagrams

### Disable mTLS (RMS backend)

Initial ingestion enters `DisableMtls(Start)` from `Initializing` once an NVOS
interface is associated. One state-controller iteration runs `Start`; later
iterations run `WaitForComplete` until the RMS job tree reaches a terminal
state. The skip conditions in the
[`DisableMtls` condition table](#sub-states-disablemtlsstate) apply before
`Start` calls CM and are not repeated here.

```mermaid
sequenceDiagram
    autonumber
    participant SCH as Switch State Handler<br/>(configuring.rs)
    participant Creds as Credential Manager
    participant DB as PostgreSQL
    participant CM as Component Manager
    participant RMS as RmsBackend
    participant RPC as RMS (librms)

    Note over SCH: State = Configuring::<br/>DisableMtls(Start)

    SCH->>Creds: get SwitchNvosAdmin credentials
    alt credentials absent or invalid
        SCH->>SCH: wait in Start (retry next iteration)
    end

    SCH->>DB: find machine interfaces for switch
    SCH->>CM: batch_disable_switch_mtls([endpoint], services)
    CM->>RMS: NvSwitchManager::batch_disable_switch_mtls
    RMS->>DB: find_rms_identities_by_macs(bmc_mac)
    DB-->>RMS: node_id, rack_id
    RMS->>RMS: build_switch_node_info(endpoint, identity)
    RMS->>RPC: batch_disable_switch_mtls(nodes, services)
    RPC-->>RMS: batch status, job_id
    RMS-->>CM: job_id or error
    CM-->>SCH: job_id or error

    alt job_id returned
        SCH->>SCH: transition to DisableMtls<br/>(WaitForComplete { job_id })
    else Unsupported
        SCH->>SCH: skip, transition to ConfigureCertificate(Start)
    else OperationOutcomeUnknown
        SCH->>SCH: transition to Error (never resubmitted)
    else RejectedBeforeDispatch or other CM error
        SCH->>SCH: StateHandlerError (retry next iteration in Start)
    end

    Note over SCH: Next iteration(s)

    SCH->>CM: get_disable_switch_mtls_job_status(job_id)
    CM->>RMS: NvSwitchManager::get_disable_switch_mtls_job_status
    RMS->>RPC: get_job_status(job_id, include_child_job_states = true)
    RPC-->>RMS: parent and child JobStatus list
    RMS->>RMS: summarize_rms_switch_job_tree
    RMS-->>CM: SwitchMtlsDisableJobStatus or error
    CM-->>SCH: status or error

    alt state = Pending
        SCH->>SCH: wait (retry next iteration)
    else state = Completed (parent and every child)
        SCH->>SCH: transition to ConfigureCertificate(Start)
    else state = Failed
        SCH->>SCH: transition to Error (certificates not submitted)
    else NotFound, OperationOutcomeUnknown, or Unsupported
        SCH->>SCH: transition to Error (certificates not submitted)
    else other CM error
        SCH->>SCH: StateHandlerError (retry next iteration in WaitForComplete)
    end
```

### Happy path (RMS backend)

One state-controller iteration runs `Start`; a later iteration runs
`WaitForComplete` until RMS reports completion.

```mermaid
sequenceDiagram
    autonumber
    participant SCH as Switch State Handler<br/>(configuring.rs)
    participant DB as PostgreSQL
    participant Creds as Credential Manager
    participant CM as Component Manager
    participant RMS as RmsBackend
    participant RPC as RMS (librms)

    Note over SCH: State = Configuring::<br/>ConfigureCertificate(Start)

    SCH->>DB: find machine interfaces for switch
    SCH->>Creds: get SwitchNvosAdmin credentials
    SCH->>CM: configure_switch_certificate(endpoint, domain_name=None, services)

    CM->>RMS: NvSwitchManager::configure_switch_certificate
    RMS->>DB: find_rms_identities_by_macs(bmc_mac)
    DB-->>RMS: node_id, rack_id
    RMS->>RMS: build_switch_node_info(endpoint, identity)
    RMS->>RPC: configure_switch_certificate(device, domain, services)
    RPC-->>RMS: job_id
    RMS-->>CM: job_id
    CM-->>SCH: job_id

    SCH->>SCH: transition to ConfigureCertificate<br/>(WaitForComplete { job_id })

    Note over SCH: Next iteration(s)

    SCH->>CM: get_configure_switch_certificate_job_status(job_id)
    CM->>RMS: NvSwitchManager::get_configure_switch_certificate_job_status
    RMS->>RPC: get_configure_switch_certificate_job_status(job_id)
    RPC-->>RMS: Started | InProgress | Completed | Failed
    opt status = Failed
        RMS->>RPC: get_job_status(job_id, include_child_job_states = true)
        RPC-->>RMS: parent and child job states with failure details
    end
    RMS-->>CM: ConfigureSwitchCertificateJobStatus
    CM-->>SCH: status

    alt status = Started or InProgress
        SCH->>SCH: wait (retry next iteration)
    else CM NotFound
        SCH->>SCH: transition to Error
    else other CM poll error
        SCH->>SCH: StateHandlerError (retry next iteration in WaitForComplete)
    else status = Completed
        SCH->>SCH: transition to RotateOsPassword
    else status = Failed
        SCH->>SCH: transition to Error
    end
```

### Skip path (no rack association)

```mermaid
sequenceDiagram
    participant SCH as Switch State Handler
    participant CM as Component Manager

    Note over SCH: ConfigureCertificate(Start), rack_id = None

    SCH->>SCH: skip certificate configuration
    Note over CM: CM not called
    SCH->>SCH: transition to RotateOsPassword
```

### Error path (job failed)

```mermaid
sequenceDiagram
    participant SCH as Switch State Handler
    participant CM as Component Manager
    participant RMS as RmsBackend
    participant RPC as RMS

    Note over SCH: ConfigureCertificate(WaitForComplete { job_id })

    SCH->>CM: get_configure_switch_certificate_job_status(job_id)
    CM->>RMS: get status
    RMS->>RPC: get_configure_switch_certificate_job_status(job_id)
    RPC-->>RMS: Failed, error_message
    RMS-->>CM: state=Failed, error
    CM-->>SCH: status

    SCH->>SCH: transition to Error(cause)
```

## Maintenance reconfiguration (`ReconfigureCertificate`)

Operator maintenance can reinstall switch certificates without leaving `Ready`
permanently. The flow reuses `certificate.rs` with
`ConfigureSwitchCertificateMode::Reconfigure`:

```text
Ready
  -> Maintenance { operation: ReconfigureCertificate, configure_certificate: Start }
  -> Maintenance { ..., configure_certificate: WaitForComplete { job_id } }
  -> Ready (success, maintenance request cleared)
  -> Error (failure)
```

Differences from bring-up:

| Aspect | Bring-up (`Configuring`) | Maintenance (`ReconfigureCertificate`) |
|--------|--------------------------|----------------------------------------|
| Missing `rack_id` | Skip to `RotateOsPassword` | `Error` |
| Missing component manager | Skip to `RotateOsPassword` | `Error` |
| Transient CM or transport error | `StateHandlerError`; retry in current sub-state | Same retry contract |
| Terminal job `Failed` | `Error` | `Error` (maintenance request cleared) |
| Success next state | `RotateOsPassword` | `Ready` |

Entry point: `switch_maintenance_requested.operation = ReconfigureCertificate`
from `Ready` or `Error`. See [Switch State Diagram](switch.md).

## Persistence

Controller state is stored in `switches.controller_state` (JSON). Example
after job submission:

```json
{
  "state": "configuring",
  "config_state": {
    "ConfigureCertificate": {
      "configure_certificate": {
        "WaitForComplete": {
          "job_id": "stub-switch-cert-job"
        }
      }
    }
  }
}
```

For this managed-switch workflow, the job ID is **only** in controller state
(unlike rack firmware upgrade, which also stores a separate
`firmware_upgrade_job` row). This is sufficient for a single-switch, single-job
certificate operation.

## Implementation map

| Layer | Location |
|-------|----------|
| State types | `crates/api-model/src/switch/mod.rs` — `DisableMtlsState`, `ConfigureCertificateState`, `ConfiguringState` |
| Job status enum | `crates/api-model/src/component_manager.rs` — `ConfigureSwitchCertificateState` |
| mTLS-disable job status enum | `crates/component-manager/src/nv_switch_manager.rs` — `SwitchMtlsDisableState` |
| Shared certificate logic | `crates/switch-controller/src/certificate.rs` |
| Bring-up handler | `crates/switch-controller/src/configuring.rs` |
| Maintenance handler | `crates/switch-controller/src/maintenance.rs` |
| CM facade | `crates/component-manager/src/component_manager.rs` |
| CM trait | `crates/component-manager/src/nv_switch_manager.rs` |
| RMS backend | `crates/component-manager/src/rms.rs` |
| Tests | `crates/switch-controller/tests/integration/` |

## Testing

Integration tests cover:

- Skip when `rack_id` or component manager is absent → `RotateOsPassword`
- `Start` → `WaitForComplete` with mock CM
- `WaitForComplete` → `RotateOsPassword` on success
- `WaitForComplete` → `Error` on failed job status
- `ConfigureCertificate` (completed or skipped) → `RotateOsPassword` → `FetchInfo` → `Validating`
- Maintenance `ReconfigureCertificate` success and failure paths

Set `DATABASE_URL` for the SQLx test harness, then run
`cargo test -p carbide-switch-controller --test integration`.

## Future work

1. Decide whether `domain` should be set explicitly (for example to `rack_id`)
   once the RMS certificate catalog contract is finalized.
2. Decide whether NSM backend should support certificate configuration or remain
   explicitly unsupported.
