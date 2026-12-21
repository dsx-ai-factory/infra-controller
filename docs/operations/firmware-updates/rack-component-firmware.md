# Rack and Tray Firmware Updates

This page describes on-demand firmware updates for racks, compute trays,
NVSwitches, and power shelves. Automatic rack ingestion and ordinary
reprovisioning use the
[rack profile firmware object](configuration.md#rack-profile-firmware-object).
NICo does not start these on-demand updates from the host or DPU drift
detectors described elsewhere in this guide. A Provider Admin submits a REST
request, and NICo Flow creates one or more asynchronous tasks to sequence the
work.

Use this path when an operator needs Flow to update a rack or selected tray.
For desired-state updates on a conventional managed host, use
[Host firmware updates](host-firmware.md) instead.

## How the request runs

The REST response confirms that the task was created; it does not mean that
the firmware update has completed. The diagram shows `Strict`, the default
execution mode.

```mermaid
flowchart TD
    A["Provider Admin submits rack or tray request"] --> B["Flow resolves targets and an operation rule"]
    B --> C["Wait for affected hosts to be ready"]
    C --> D["Start update through NICo Core"]
    D --> E["Component backend applies firmware"]
    E --> F["Flow polls component status"]
    F --> G{"Terminal result?"}
    G -- No --> F
    G -- Success --> J{"NVOS update with reserved compute?"}
    J -- No --> H["Task succeeds"]
    J -- Yes --> K["Graceful compute shutdown; confirm off"]
    K --> L["Power compute on; confirm on"]
    L --> H
    K -- Failure or timeout --> I
    L -- Failure or timeout --> I
    G -- Failure or timeout --> I["Task fails with a report"]
```

Before dispatching a disruptive operation, Flow checks persisted component
readiness. A compute-tray update checks the targeted hosts. An NVSwitch or
power-shelf update checks the hosts in the owning rack, because those devices
can affect every tenant in that rack. Flow waits for up to 30 minutes and
checks every 5 seconds by default.

If readiness information is missing, the current implementation logs a warning
and allows the operation to proceed. Do not treat the readiness check as a
substitute for confirming the maintenance scope and tenant impact.

## Compute restart after NVOS updates

A Flow firmware task that updates NVOS on a selected NVSwitch tray includes
a graceful restart of compute trays in that rack.
This includes tray requests with `targets: ["nvos"]` and whole-bundle updates
with omitted or empty `targets`. A layered `version` that excludes NVSwitch,
a non-NVOS subset such as `targets: ["bmc"]`, or a custom rule without an
NVSwitch firmware action does not trigger this restart.

In `Strict` mode, a failed preceding firmware stage prevents the restart.
`BestEffort` retains the restart steps: failed or unknown compute targets are
excluded while healthy peers can continue. NVSwitch failures block dependent
compute restarts. These failures still leave the task `Failed`.

Before admission, Flow validates every compute tray reserved for restart,
including trays outside the firmware selection. An unaddressable restart target
rejects the request in either execution mode; `BestEffort` does not drop it from
the restart scope.

Flow saves the compute membership when it admits the task and includes those
compute trays in conflict checks. A queued task keeps that membership; compute
trays added later are excluded. Before dispatch, Flow checks for missing reserved
components if the resolved rule still requires the restart. A missing component
then fails the task before firmware dispatch. If the resolved rule no longer
includes the NVOS update, the automatic restart is omitted.
Only the original firmware selection receives firmware; adding compute to the
restart scope does not add a compute firmware update.
If a queued task's rule changes to require a restart that was not reserved at
admission, the task fails before firmware dispatch; submit a new task to reserve
the required compute scope.

The restart uses Flow's graceful shutdown, confirmation of the off state,
power on, and confirmation of the on state. It does not fall back to forced
shutdown. Restart failures or timeouts fail the task, and the task report
includes the two additional compute stages. Cancellation or failure after
shutdown can leave compute off; inspect task status and device state before
requesting recovery. The request's `overrideReadinessCheck` also applies to
these power operations.

## Choose the endpoint

All endpoints require the Provider Admin role. `siteId` is required in every
request body and must identify a site owned by the provider organization.

| Scope | Endpoint | Selection |
|---|---|---|
| One rack | [`PATCH /v2/org/{org}/nico/rack/{rack-id}/firmware`](api:PATCH/v2/org/{org}/nico/rack/{id}/firmware) | The rack in the URL. |
| Several or all racks | [`PATCH /v2/org/{org}/nico/rack/firmware`](api:PATCH/v2/org/{org}/nico/rack/firmware) | Supply a nonempty `filter.names` list naming every intended rack, including for site-wide updates. |
| One tray | [`PATCH /v2/org/{org}/nico/tray/{tray-id}/firmware`](api:PATCH/v2/org/{org}/nico/tray/{id}/firmware) | The tray in the URL. |
| Several or all trays | [`PATCH /v2/org/{org}/nico/tray/firmware`](api:PATCH/v2/org/{org}/nico/tray/firmware) | Optional `filter`. No filter means all compute, NVSwitch, and power-shelf trays in every site rack. |

The batch tray filter supports:

| Filter | Meaning |
|---|---|
| `rackId` or `rackName` | Select trays in one rack. These fields are mutually exclusive. |
| `type` | Select exactly `Compute`, `NVSwitch`, or `PowerShelf`. |
| `componentIds` | Select component IDs of the specified `type`; `type` is required. |
| `ids` | Select tray UUIDs. |
| `slotId` | Select a rack slot; requires `rackId` or `rackName`. |

Rack selection cannot be combined with `ids` or `componentIds`. Prefer a
single-rack or single-tray request for the first update of a new firmware
bundle. A batch request can affect the entire site.

## Describe the update

The request supports these controls in addition to `siteId`:

| Field | Purpose |
|---|---|
| `version` | Optional firmware input. Flow extracts component-specific values from layered JSON. A non-layered value that contains at least one non-whitespace character is forwarded unchanged. For a rack-scale RMS component with an omitted, null, empty, or whitespace-only value, Core fetches the owning rack profile's `firmware_object.url`. See [Choose the firmware object format](#choose-the-firmware-object-format). |
| `targets` | Optional firmware sub-parts for rack and tray requests. Flow routes each name only to applicable tray types within the selected rule, inventory, and version scope. See [Select firmware sub-parts](#select-firmware-sub-parts). |
| `ruleId` | Pins the task to a custom Flow operation rule. When omitted, Flow resolves a rule and falls back to its built-in firmware rule. |
| `executionMode` | `Strict` (default when omitted) rejects selected targets without a usable device ID or supported management MAC and stops after a stage failure. `BestEffort` skips those targets and lets healthy peers continue after individual failures; failed or unknown targets leave later work. Later component types remain blocked by failed earlier types. Every selected rack must retain executable work. Exclusions and failures remain in the report and leave the final task `Failed`. |
| `overrideReadinessCheck` | Bypasses Flow's readiness gate and tells Core to bypass its state controller where supported. Use only during supervised maintenance after tenant impact has been accepted. |
| `overrideVersionCheck` | Defaults to `false`. Requests an update without version-based skip or downgrade checks; enforcement depends on the backend. Does not bypass readiness checks. |
| `downloadCredentials` | Optional firmware-download credentials, shared or scoped by component type. See [Firmware authentication](#firmware-authentication). |
| `authenticationData` | Deprecated alias of `downloadCredentials`. Supply at most one non-null alias. |
| `deviceCredentialOverrides` | Optional BMC/NVOS login pairs for direct tray firmware updates and status polling. Requires `overrideReadinessCheck: true`. See [Device login overrides](#device-login-overrides). |

`version` carries the target firmware input. Its representation is a contract
between the caller and the component backend selected for the target, so the
REST API does not assign it one universal schema. Flow preserves the string
except when it unwraps the optional per-component-type mapping described below;
the selected component manager or its backend validates and interprets the
value.

When using the rack profile's desired firmware, each Core firmware request must
target a single rack. Flow splits rack, NVLink domain, and tray batch requests
into one task per rack. The built-in firmware rule batches each component type
within that rack's task. Batch requests can therefore omit `version` and use
each rack profile's desired firmware for rack-scale RMS components. An empty
or whitespace-only value for a selected component type in layered input uses
the same per-rack resolution.

The REST response remains asynchronous when `version` is omitted. Core resolves
the desired firmware object when the Flow task reaches each rack-scale RMS
component. A missing rack assignment, rack profile, or `firmware_object` source,
or a failed fetch, empty response, or invalid JSON response, fails the Core
firmware activity and the Flow task.

Non-RMS compute updates retain their existing empty-version behavior.

### Select firmware sub-parts

Both rack firmware endpoints forward `targets` to Flow. In each selected rack,
each requested name must match a firmware action in the selected rule, resolved
inventory, and per-tray version scope. Flow checks every rack before creating
tasks. The REST API returns HTTP 412 if any selected rack has an unmatched name.

Flow gives each tray type only its applicable subset. A type with no matching
sub-parts skips every rule step, including power actions. For example,
`targets: ["bios"]` selects Compute and NVSwitch BIOS and skips PowerShelf
steps. `targets: ["nvos"]` selects only NVSwitch.
See the [per-tray target lists](#component-behavior) for supported names.

Unknown names or names with no matching firmware action in that scope are
rejected before dispatch. Managers that implement pre-dispatch option validation
can also reject unsupported options at that point. Other restrictions are
checked during the firmware activity, after the step's `pre_operation` actions.

For example, the NICo compute manager requires ingested machine IDs for `dpu`
reprovisioning and rejects MAC-address targets during the firmware activity.
A custom rule's preceding `pre_operation` actions, including power actions,
can already have taken effect when that request fails. Backend restrictions
fail the operation rather than silently skip a selected device; failures after
dispatch can leave partial completion.

Omitted or empty `targets` retains the selected rule's backend defaults and
does not opt into DPU reprovisioning. Request `dpu` explicitly for that path.
The selected rule still determines which tray types participate; adding a
PowerShelf target does not add a PowerShelf firmware step to a rule that
has none.

### Choose the firmware object format

Flow defaults to the `nico` component managers, which route updates through
Core's Component Manager. For RMS-backed compute, NVSwitch, and power shelf
updates, an explicit override requires the complete SOT firmware-object JSON
document produced by the firmware release process, serialized as a string.

For compatibility, when Flow's compute component manager is explicitly set to
[`nicolegacy`](../../configuration/flow-component-manager.md#selecting-the-compute-implementation),
use a compute tray endpoint without `version` or `targets` for on-demand host
updates. Core selects the bundle from the configured
[host firmware catalog](configuration.md#host-firmware-catalog).

#### SOT firmware-object JSON

RMS firmware is described by a source-of-truth (SOT) firmware object: a JSON
document containing the bundle identity and the artifacts RMS must apply. The
document comes from the platform's firmware release process; it is distinct
from the [host firmware catalog](configuration.md).

A SOT export has the following structure. This abbreviated example documents
the field hierarchy; it is not valid firmware-update input. Always submit the
complete document produced by the release process.

```json
{
  "ProductName": "ExampleRackSystem",
  "Milestones": [
    {
      "Name": "example-release",
      "State": "Onboarded",
      "BoardSKUs": [
        {
          "Name": "Example-Switch-Tray",
          "Type": "Switch Tray",
          "Components": {
            "Software": [],
            "Firmware": [
              {
                "Component": "BMC+CPLD",
                "Version": "1.2.3",
                "Type": "Prod",
                "FileNames": ["switch-firmware.fwpkg"],
                "Locations": [
                  {
                    "Location": "/firmware/example/switch-firmware.fwpkg",
                    "LocationType": "FILE",
                    "PackageName": "",
                    "Type": "Firmware",
                    "FileName": "switch-firmware.fwpkg"
                  }
                ],
                "SubComponents": [
                  {
                    "Component": "BMC",
                    "Version": "1.2.3",
                    "Type": null
                  }
                ]
              }
            ]
          }
        }
      ]
    }
  ]
}
```

To override the rack profile's desired firmware object, serialize the complete
JSON document into the REST `version` string.

When all selected component backends use RMS, `version` can hold one shared
SOT document. No additional flag is required. The document must
contain the board SKUs and artifacts needed by every component type selected
by the operation rule. Its decoded shape is:

```text
{
  "ProductName": "ExampleRackSystem",
  "Milestones": [{
    "Name": "example-release",
    "BoardSKUs": [
      {"Type": "Compute Node", "Components": { ... }},
      {"Type": "Switch Tray", "Components": { ... }},
      {"Type": "Power Shelf", "Components": { ... }}
    ]
  }]
}
```

The ellipses represent the complete component and artifact metadata from the
SOT export; they are not literal request content. Because this object has none
of the reserved top-level keys `compute`, `nvswitch`, and `powershelf`, Flow
passes the same serialized document unchanged to every component manager
selected by the operation rule.

For a rack request that needs a different value for each component type,
`version` can contain a layered JSON document with `compute`, `nvswitch`, and
`powershelf` keys. Flow extracts the relevant value before calling each
component manager. Each value must satisfy that component's backend contract.
For RMS-backed components, the decoded shape is:

```text
{
  "compute": {"ProductName": "ExampleComputeSystem", "Milestones": [ ... ]},
  "nvswitch": {"ProductName": "ExampleSwitchSystem", "Milestones": [ ... ]},
  "powershelf": {"ProductName": "ExamplePowerSystem", "Milestones": [ ... ]}
}
```

The ellipses stand for complete SOT documents in this RMS-specific example;
they are not literal request content. Flow forwards object values as raw JSON and
unquotes string values before forwarding them. The outer REST `version` field
remains a string in both the shared and layered forms.

If a layered document omits a component-type key, Flow skips every rule step
for that component type, including pre/post actions and later stages. Those
steps are reported as skipped. The component's targets remain available to
cross-component readiness checks in selected steps.

### Firmware authentication

`downloadCredentials` accepts exactly one of `shared` (an opaque credential
string) or `perComponent` (an object with optional `compute`, `nvswitch`, and
`powershelf` credential strings). Unknown keys are rejected at both levels.
Omission or `null` supplies no credentials; empty strings or an empty
`perComponent` object also supply none. Missing component entries do not
inherit another type's credential. Do not encode component mappings inside
`shared`. Non-empty credentials are not supported for DPU-only updates or by
the legacy NICo compute firmware controller.

For RMS-backed updates, the selected credential is the artifact access token.
Without a token, Core sends `NOAUTH`. Non-empty credentials require Flow's
[persisted firmware authentication](../../architecture/flow.md#persisted-firmware-authentication)
encryption configuration. Keep credentials out of shell arguments and logs.

### Device login overrides

For single and batch tray firmware updates, `deviceCredentialOverrides` accepts
`bmc` and `nvos` objects. Each supplied object requires nonempty `username` and
`password` strings; at least one object is required. Unknown fields are rejected.
`bmc` applies to compute/switch BMCs or power-shelf PMCs. `nvos` is supported only
for switch trays. Every selected tray receives the same supplied login pairs.

Omitting the field, supplying `null`, or omitting an individual pair retains the
configured credential lookup for that pair. A failed login with a supplied pair
does not fall back to stored credentials. These device logins are separate from
`downloadCredentials`, which authenticates firmware file downloads.

In a firmware rule, each `PowerControl` action requires an explicit
`parameters.operation`, such as `restart`.
For a single-tray request, an existing power action that follows successful
firmware work on the same tray also uses the supplied pairs for direct
dispatch. Related compute restarts use those trays' configured credentials.
Batch requests use their overrides for firmware and firmware status polling.
A backend that registers devices during power dispatch can write the supplied
credentials again for the reboot.

Device overrides require `overrideReadinessCheck: true` and a supported direct
tray firmware path. Rack REST endpoints ignore `deviceCredentialOverrides` and
do not forward it to Flow. Standalone compute reprovisioning, DPU updates,
the Core compute backend, legacy compute controllers, schedules and operation-run
templates do not support them. Devices targeted by BMC MAC must already be present in Flow
inventory. An asynchronous task can fail if its resolved device or backend does
not support the requested options. Power shelves also require an operation rule
that includes their firmware step.

Flow encrypts device overrides before persisting tasks or passing them through
Temporal. Firmware dispatch, firmware status polling and eligible same-tray
power dispatch decrypt the overrides inside their activities. Task reads and
audit logs do not return the values. Core does not write overrides to
its credential store; backend registration can persist them in its own store.
The same Flow encryption key must remain available through retries and restarts.

This protection begins at Flow. For the earlier REST API-to-site hop, refer to
[proxy confidentiality limitations](../../architecture/flow.md#persisted-firmware-authentication).
The shared proxy correction is tracked in [#9433](https://github.com/dsx-ai-factory/infra-controller/issues/9433).

Deploy matching Core, Flow, REST and Site Agent versions, replacing older Flow workers before
accepting tasks with device overrides. Existing clients can continue using
`authenticationData`; sending both download-authentication aliases with non-null
values is rejected.

## Submit an update

This rack-scale RMS request updates only the BMC and BIOS targets on one
compute tray:

```json
{
  "siteId": "2b88bb63-9a21-4bad-b113-68a54aa6e3dd",
  "version": "<complete SOT firmware-object JSON serialized as a string>",
  "targets": ["bmc", "bios"]
}
```

The response contains the task IDs to monitor:

```json
{
  "taskIds": ["c5e00a88-9b42-4e2b-a237-63e787f698ef"]
}
```

To update all racks named `A01` and `A02`, submit a batch rack request:

```json
{
  "siteId": "2b88bb63-9a21-4bad-b113-68a54aa6e3dd",
  "filter": {
    "names": ["A01", "A02"]
  },
  "version": "<complete or layered firmware target serialized as a string>"
}
```

## Roll out an SOT from canary to production

Use this procedure for RMS-backed racks when promoting a new SOT firmware
object. The rollout has three gates: update the canary racks with an explicit
SOT, promote that SOT as the ingestion default, then update the remaining
existing racks.

An explicit REST `version` changes only the requested update. It does not
change `[rack_profiles.<profile-id>.firmware_object].url` or the document
served there. If you update existing racks without promoting that source,
newly ingested hardware can still receive the previous firmware.

### Prepare the rollout

Before submitting an update, prepare the following information:

1. **Identify the site, canary rack IDs or names, remaining rack names, and
   the rack profile used by each group.**
   Group hardware by compatible SOT and operation rule; do not send one
   platform's SOT to unrelated hardware.
1. **Obtain the complete candidate SOT from the firmware release process.**
   Preserve a copy of both the candidate and the previous production SOT,
   along with their artifact locations and the profile's configured URL.
   Keep the candidate unchanged throughout validation and rollout.
1. **Confirm the maintenance scope, tenant impact, firmware-download
   credentials, activation requirements, and canary acceptance criteria.**
   Use the same operation rule and component scope for validation and the
   corresponding production updates. The [built-in rule](#default-sequencing)
   excludes power shelves. NVOS updates trigger a graceful compute restart,
   as described [above](#compute-restart-after-nvos-updates).

<Steps toc={true}>

### Update and validate the canary racks

Submit an on-demand update for a single canary rack, or use
`PATCH /v2/org/{org}/nico/rack/firmware` with a nonempty `filter.names` list. For
example, this request body selects only racks `A01` and `A02`:

```json
{
  "siteId": "2b88bb63-9a21-4bad-b113-68a54aa6e3dd",
  "filter": {
    "names": ["A01", "A02"]
  },
  "version": "<complete candidate SOT firmware-object JSON serialized as a string>"
}
```

Replace the example site and rack names with the canary selection. Serialize
the complete candidate document as described in
[SOT firmware-object JSON](#sot-firmware-object-json); the placeholder above
is not firmware input. Supply `ruleId` and `downloadCredentials` when required
by the selected rule and artifact source. Keep readiness and version checks
enabled unless a diagnosed condition requires an approved override.

[Monitor every returned task](#monitor-and-cancel-tasks) to a terminal result.
Inspect the stage reports for failed or skipped work, verify installed
firmware and any required activation, and complete the platform's canary
acceptance checks. A task-creation response alone does not clear the canary.
For each affected rack profile with switches, confirm that the candidate SOT
contains an NVOS image whose firmware type matches `rack_hardware_class`.
Use `prod` when `rack_hardware_class` is omitted.
If any check fails, stop here and retain the previous ingestion SOT.

### Promote the ingestion SOT

After the canary passes, publish the exact validated SOT document at the URL
configured under each affected rack profile's `firmware_object`. Use the
artifact repository's publication process. If the repository uses immutable
URLs, update the profile's `url` to the validated document through the site's
configuration deployment process instead. Confirm that the running NICo
configuration uses the intended URL.

Read back the document from that URL and compare it with the validated SOT.
Confirm that NICo can fetch it and that RMS can access its referenced
artifacts with the configured credentials. Coordinate hardware admissions
during the change: an ingestion already using the previous SOT needs separate
verification. The [rack compute-tray pre-ingestion path](pre-ingestion.md#rack-compute-trays)
and automatic rack maintenance consume the profile's SOT; changing the source
does not retarget firmware jobs already submitted to the backend.

From promotion until each rack's batch, coordinate or track ordinary
reprovisioning of existing racks. Include any resulting firmware changes in
the rollout record.

Complete this step **before expanding the rollout**. Updating the ingestion
default keeps newly admitted hardware aligned with the production target;
it does not submit site-wide on-demand updates for existing racks.

### Update and verify the remaining racks

Submit on-demand updates for the remaining compatible racks using the same
validated SOT in `version`. Use nonempty rack-name batches to control scope.
For a site-wide rollout, explicitly list every intended compatible rack in
those batches. An omitted, null, or empty filter, including an empty names
list, is rejected before task creation; it does not select every rack.

Monitor every task and verify installed and activated firmware for each
selected component type. Also verify newly ingested hardware against the
promoted SOT. Record the SOT identity, profile URLs, rack selection, task IDs,
and validation results so partial completion is visible.

If a production batch fails, pause further batches and inspect task reports,
backend status, and component inventory before retrying. Failure or
cancellation does not undo completed firmware work. Restoring the previous
SOT source affects subsequent consumers; it does not roll back flashed
hardware. Use the platform's approved recovery procedure before attempting a
downgrade, and keep the ingestion target consistent with the recovery plan.

</Steps>

## Default sequencing

When no site-specific rule or `ruleId` applies, Flow uses this built-in rule:

| Stage | Component type | Status polling | Maximum activity attempts |
|---|---|---|---|
| 1 | Compute | Every 2 minutes, with a 2-hour polling budget | 5 |
| 2 | NVSwitch | Every 2 minutes, with a 2-hour polling budget | 5 |

The polling budget applies to each firmware action batch and starts after its
update submission succeeds. Activity retries do not restart that clock. This is
not a total task deadline: readiness waits, submission, additional batches, and
compute restart add separate time.

The stages run in order. In `Strict` mode, a failed or timed-out stage fails the
task. A stage that has no matching components is reported as skipped.

NVOS updates append the [compute restart sequence](#compute-restart-after-nvos-updates)
after the firmware stages: graceful shutdown, confirm off, power on, and confirm
on. This sequence does not perform an AC power cycle.

The built-in rule excludes power shelves; use an approved custom rule to update
them. If firmware activation requires an AC power cycle, submit a separate
power-recycle task or include it in a custom rule. See the
Flow [Operation Rules Guide](../flow/operation-rules.md).

## Component behavior

### Compute trays

Supported `targets` are:

`bmc`, `bios`, `cec`, `nic`, `cpld_mb`, `cpld_pdb`, `hgx_bmc`,
`combined_bmc_uefi`, `gpu`, and `cx7`.

Omitting `targets` asks Core to update all components represented by the
selected firmware bundle. It does not include DPU reprovisioning.

`dpu` is a special, explicit-only compute target. NICo first submits any
compute-tray update, then reprovisions the DPU on each selected host serially.
The request's `version` is ignored for the DPU branch; its target comes from
site configuration. Use `targets: ["dpu"]` for a DPU-only request. Refer to
[Assigned hosts and operator requests](dpu-firmware.md#assigned-hosts-and-operator-requests)
before using this path.

Core routes conventional standalone machines through the managed-host firmware
workflow and rack-scale compute trays through the configured rack state
controller or component backend. Consequently, a single REST shape can start
different internal workflows depending on the hardware model.

For rack-scale RMS updates, Core resolves an omitted version from the owning
rack profile before state-controller or direct-backend dispatch.

### NVSwitches

Supported `targets` are `bmc`, `cpld`, `bios`, and `nvos`. Omitting `targets`
passes an empty component list to Core, which means all supported switch
components for the selected backend.

When `version` is omitted, Flow calls Core with an empty target. Core resolves
the owning rack profile's desired firmware object before starting an RMS update.
Non-RMS direct updates skip dispatch when every switch matches a configured
desired firmware entry; otherwise Core forwards the empty target to the backend.

### Power shelves

Supported `targets` are `pmc` and `psu`. If `targets` is omitted, the current
Flow component manager updates only `pmc`.

Power shelves are not present in the built-in firmware rule, so a power-shelf
tray request needs an operation rule that contains a `PowerShelf` firmware
step. For RMS updates, Core resolves an omitted version from the owning rack
profile before state-controller or direct-backend dispatch.

With state-controller dispatch, a firmware request posts shelf reprovisioning
requests only when its rack maintenance also targets at least one compute tray
or switch, as full-rack maintenance does. A shelf-only request skips the rack
firmware stage before any shelf request is posted, so it neither updates the
shelf nor records a skip, regardless of the flag below. Direct-backend dispatch
does not use rack reprovisioning requests.

When NVLink Domain maintenance posts a shelf request, the shelf acts on it only when
`power_shelf_state_controller.rack_firmware_reprovisioning_enabled` is `true`
(Helm value `powerShelfStateController.rackFirmwareReprovisioningEnabled`).
The default is `false`: the shelf skips the rack request, and `FindPowerShelves`
reports the skip in `status.rack_firmware_reprovisioning_skip`. Refer to
[power shelf participation](../../architecture/state_machines/nvlink_domain.md#power-shelf-participation)
for how the skip is recorded and cleared.

## Monitor and cancel tasks

Use [Retrieve a Task](api:GET/v2/org/{org}/nico/task/{id})
to read each returned task ID until it reaches `Succeeded`, `Failed`, or
`Terminated`:

```http
GET /v2/org/{org}/nico/task/{task-id}?siteId={site-id}
```

The task report records each rule stage and component step as `pending`,
`running`, `completed`, `failed`, or `skipped`. On failure, inspect both the
top-level `message` and the report's stage or step `error`.

You can also
[list tasks for a rack](api:GET/v2/org/{org}/nico/rack/{id}/task)
or [list tasks for a tray](api:GET/v2/org/{org}/nico/tray/{id}/task).

The `activeOnly=true` query parameter restricts the result to non-terminal
tasks, and the `includeReport=true` query parameter includes the stage and
step report.

```http
GET /v2/org/{org}/nico/rack/{rack-id}/task?siteId={site-id}&activeOnly=true&includeReport=true
GET /v2/org/{org}/nico/tray/{tray-id}/task?siteId={site-id}&activeOnly=true&includeReport=true
```

[Cancel a Task](api:POST/v2/org/{org}/nico/task/{id}/cancel)
is best effort. It terminates a pending, running, or waiting task, but it cannot
undo firmware work already accepted by a hardware backend. Completed and
failed tasks cannot be cancelled.

```text
POST /v2/org/{org}/nico/task/{task-id}/cancel

{"siteId":"<site-id>"}
```

After cancellation or failure, inspect component status before retrying. Do not
assume that every component remained on its previous version.
To read installed versions and expectations for one tray or its rack, see
[Read Installed and Expected Firmware](../../manuals/rack_level_admin.md#read-installed-and-expected-firmware).

## Inspect Core component status

The `component-manager` commands call NICo Core directly. Use them to inspect
the backend's view of a running REST task or for platform-specific recovery.
They do not create a Flow task or apply its operation rule.

For a direct RMS switch update that stages a firmware-object phase after NVOS,
status polling can submit that next phase. Poll by BMC MAC against the
`nico-api` instance that submitted the update.
An empty job list or a completed job alone does not establish whole-update or
installed-firmware completion. See
[RMS switch update polling](../../architecture/backends/rms.md#switch-update-polling)
for instance, restart, and concurrency limits.

Before running the
[switch status command](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/component-manager/component-manager-get-firmware-update-status-switch.md),
configure `API_URL` to use your site's endpoint for the `nico-api` instance
that submitted the update. A load-balanced service address can route the poll
to a different instance. Use the BMC MAC to select the switch in the following
command:

```sh
nico-admin-cli component-manager get-firmware-update-status switch \
  --mac-address 00:11:22:33:44:55
```

For ingested devices, the commands also accept their inventory identifiers:

```sh
nico-admin-cli component-manager get-firmware-update-status rack \
  --rack-id <rack-id>

nico-admin-cli component-manager get-firmware-update-status compute-tray \
  --machine-id <machine-id>

nico-admin-cli component-manager get-firmware-update-status switch \
  --switch-id <switch-id>

nico-admin-cli component-manager get-firmware-update-status power-shelf \
  --power-shelf-id <power-shelf-id>

nico-admin-cli component-manager get-firmware-versions switch \
  --switch-id <switch-id>
```

Core also exposes direct update commands. Prefer the REST workflow for normal
rack operations because it provides readiness checks, ordering, task reports,
and cancellation. Direct commands require the operator to provide those
safeguards.

For RMS-backed compute trays, switches, or power shelves, pass a SOT file rather
than embedding it on the command line:

```sh
nico-admin-cli component-manager update-firmware compute-tray \
  --machine-id <machine-id> \
  --sot-json-file ./compute-firmware-object.json

nico-admin-cli component-manager update-firmware switch \
  --switch-id <switch-id> \
  --sot-json-file ./switch-firmware-object.json \
  --component bmc,cpld,bios,nvos

nico-admin-cli component-manager update-firmware power-shelf \
  --power-shelf-id <power-shelf-id> \
  --sot-json-file ./power-shelf-firmware-object.json \
  --component pmc,psu
```

Run `nico-admin-cli component-manager update-firmware --help` for the complete
command options. Refer to the
[NVLink Domain state machine](../../architecture/state_machines/nvlink_domain.md)
for lower-level execution details.

## Troubleshooting

| Symptom | Check |
|---|---|
| No work starts after the REST response | Read the returned task. It may be waiting at the readiness gate or for an earlier rule stage. |
| Task fails after about 30 minutes | Inspect the error for component IDs blocked by the readiness gate. Confirm tenant state and the persisted component operation status. |
| Stage times out | Check Core and backend status. The built-in firmware rule has a 2-hour polling budget per firmware action batch, starting after update submission succeeds. Activity retries do not reset it. A task whose workflow started before an upgrade keeps the budget recorded with it, and a custom rule uses its own `poll_timeout`. A backend job can still be running when Flow times out. |
| Rack-scale update fails before dispatch with an omitted or empty `version` | Confirm that the failed Core firmware request targets one rack. Verify that the rack profile has a configured, reachable `firmware_object.url` that returns a JSON object. |
| Rack-scale update rejects an explicit `version` | Confirm that `version` contains a valid SOT JSON object, serialized as a string, and that the selected firmware-download credential can access the referenced artifacts. |
| Power-shelf request succeeds without updating a shelf | Confirm that the resolved operation rule contains a `PowerShelf` step. The built-in rule excludes power shelves. A shelf-only request through the state controller does not update shelves. If `FindPowerShelves` reports `status.rack_firmware_reprovisioning_skip`, enable `rack_firmware_reprovisioning_enabled`. Before submitting a new rack request, inspect the backend job and component inventory; a retry can resubmit compute or switch firmware work. |
| Firmware was flashed but is not active | Determine whether the platform requires an AC cycle. The built-in firmware rule does not include one. |
| Retry begins from an uncertain state | Inspect per-component status and inventory first. A Flow task failure or cancellation does not roll hardware back. |

Set `overrideReadinessCheck: true` only after diagnosing a readiness block and
confirming that the affected hardware is in a supervised maintenance window.
The override bypasses a tenant-safety guard and may also send the update
directly to the component backend instead of through Core's state controller.
