# Rack-Level Administration

NICo allows site administrators to manage bare metal for NVIDIA Multi-Node NVLink (MNNVL) systems such as GB200, providing the necessary rack-level topology, operations, and automation needed for hardware lifecycle management and resource provisioning.

NICo supports the rack component ("tray") grouping schema with topology and location for rack, NVLink domain, and future larger rack grouping units such as row, scalable unit, and super pods. It manages the following components on GBx00 racks:

- Compute tray
- NVSwitch tray
- Powershelf tray

NICo provides APIs and automated workflows to manage these components for the following core lifecycle management task categories:

- Inventory management with topology and location
- Firmware management with NVLink domain firmware consistency
- Power management with dependency and sequencing

## Dependencies

Rack-level administration does not require one fixed backend stack. NICo Core
must be configured with a component-manager backend for each role being managed:

- [RMS](../configuration/rms.md) can provide compute, switch,
  and power-shelf management. NVSwitch ingestion and NMX-C configuration need
  the `rms` switch backend; refer to
  [NVSwitch and NVLink Requirements](../architecture/backends/rms.md#nvswitch-and-nvlink-requirements).
- An externally managed NSM is required only when the switch backend is set to
  `nsm`.
- An externally managed PSM is required only when the power-shelf backend is
  set to `psm`.

The NICo deployment charts do not install NSM or PSM. Their Core backend
configuration remains available for sites that operate those managers as
external services.

NICo Flow is required for deployments using the HW Lifecycle REST API and its
workflow orchestration. Clients using NICo Core APIs directly do not require
NICo Flow. The following diagram shows the Flow-based REST deployment and its
control and data paths.

![Dependencies](../static/rack-level-admin-dependencies.svg)

## Architecture

The end-to-end service path for NICo rack-level administration goes in the following order between services.

**HW Lifecycle REST API \-\> NICo Flow \-\> NICo Core \-\> Component HW Backend**

![Architecture](../static/rack-level-admin-architecture.svg)

- **HW Lifecycle REST API**: NICo provides all rack-level administration operations via a set of HW Lifecycle REST APIs. Besides providing inventory, bringup, validation, power control, and firmware update functionalities for racks and trays (rack components), it supports referencing racks using the DCIM-supplied rack ID (e.g., “A12”) and referencing trays using rack-based tray addressing (e.g. “Rack A12 Tray Slot 19” or “Rack A12 Compute Tray \#3”), in addition to using tray serial numbers or BMC MAC addresses. It also exposes the task sequences running, pending, or completed on racks and trays, and allows cancellation. Non-rack compute machines are also supported.

- **NICo Flow**: The REST APIs are supported via NICo Flow, which is a NICo software component (discrete service) that uses NICo Core APIs to orchestrate hardware operation sequences and automate hardware operations, with user-defined customization via dynamic rules and policies, in order to scale both operation of AI-factory hardware and the evolution of AI-factory software stack, by abstracting the topology and details of the mechanics of updates, maintenance, and responding to state changes in the datacenter.

  NICo Flow contains software-defined states for managing a site, such as those for task and workflow, user-customizable operation sequence and automation, as well as user-defined policies such as those for HW gating (preventing risky conditions in HW automation), remediation (dealing with broken or degraded HW or services), and leak handling.

- **NICo Core**: NICo Flow calls NICo Core service to perform the actual HW management operations. NICo Core is the original main NICo service that provides all the critical features for bare-metal management, such as HW inventory and credential management, discovery and ingestion, state machines for power control and firmware update of component HW, managed host and VPC resource, and HW health reports. NICo Core contains all hardware-defined states for component HW and state-based automations.

- **Backend**: Previously, NICo Core accessed machines directly via BMC. With rack-scale systems, we now have more types of component HW (compute, switch, and powershelf), as well as more ways to access these components (BMC and NVUE). The complexity of these HW access and management operations are now moved out of NICo Core into the backend for NICo. NICo backend is an extensible interface for different types of hardware to be plugged into and managed by NICo.

NICo Core supports NVSwitch Manager (NSM) and PowerShelf Manager (PSM)
backends for switch and power-shelf access. NVIDIA Rack Management Service (RMS)
can serve compute, switch, and power-shelf roles and provides rack-level power
and firmware operations. Refer to
[RMS Configuration](../configuration/rms.md)
for RMS configuration requirements and a link to the RMS compatibility
reference. Confirm hardware support against the deployed RMS release.

## Rack-Level Operations

<Steps toc={true}>

<Step title="Expected Inventory">

NICo needs to be loaded with the expected rack equipment inventory to be managed. In most cases, the information should be available from a DCIM service.

See [Expected Inventory](../provisioning/expected-inventory.md) for resource
relationships, registration, reconciliation, and removal workflows.

The expected inventory often contains the following information:

- **NVLink Domain**
  - ID/Name
  - Description
  - Racks in the domain
- **Rack**
  - ID/Name
  - Vendor
  - Model
  - Serial Number
  - Location
  - Description
  - Trays in the rack
- **Tray**
  - ID
  - Type
  - Vendor
  - Model
  - Serial Number
  - In-rack information, including the rack ID, slot number, and tray index
  - Description
  - SKU, including firmware-updatable devices in the tray

</Step>

<Step title="Inventory Bringup">

After NICo imports the expected inventory, it goes through the following workflow to discover and ingest the trays and bring up the rack and NVLink domain.

1. NICo discovers compute, switch, and power shelf trays through DHCP.
1. NICo explores these trays and ingests them for management.
1. The Site administrator starts rack bringup.

In v2.5.0, the [rack controller](../architecture/state_machines/rackstatemachine.md)
starts ingestion when the number of ready switches meets the rack profile
minimum. It runs maintenance before the rack becomes ready.

With [Domain-based rack maintenance](https://github.com/dsx-ai-factory/infra-controller/pull/10389),
the rack becomes ready when the discovered and ready switch counts meet
the rack profile minimum. The [NVLink Domain](../architecture/state_machines/nvlink_domain.md#discovering)
starts ingestion when NICo discovers every declared tray and all declared
switches are ready. It updates firmware and performs the configured bringup
operations before becoming ready. Missing trays still raise rack health alerts.

</Step>

<Step title="Actual Inventory and Validation">

NICo monitors the discovered and ingested trays and racks. It reports the actual inventory with dynamic information such as power status and installed firmware versions. It also compares the actual inventory against the expected inventory, and reports on any discrepancies (e.g. wrong rack installed, wrong slot installed, or wrong serial number).

Rack and tray inventory includes synchronized health snapshots. See
[Monitoring and Health](../operations/monitoring-health.md#rack-and-tray-health-snapshots)
for freshness and empty-report semantics, and
[Leak Detection and Handling](../operations/leak-detection-handling.md)
for leak-specific status.

</Step>

<Step title="Power Control">

NICo provides power control for racks as well as arbitrary groupings of trays in racks, following predefined or customized power operation sequences.

Power operations are asynchronous and tracked as Flow tasks. See
[REST power operations](../operations/flow/operation-rules.md#rest-power-operations)
for supported states, AC power-cycle limitations, and task monitoring.

**Sample Rack Power On Sequence:**

1. Power on power shelves.
1. Wait for all compute and switch trays to show up in NICo (via DHCP and BMC exploration).
1. [Future, **Configurable**] Perform leakage detections on all trays in the rack which are liquid cooled. If any leakage is detected, pause (or cancel) the operation.
1. Power on the switch tray hosts.
1. Power on the compute tray hosts.

**Sample Rack Power Off Sequence**

1. Power off the compute tray hosts and wait for all to be off.
1. Power off the switch tray hosts and wait for all to be off.
1. Power off the power shelves and wait for all to be off.

</Step>

<Step title="Firmware Management and Upgrade">

NICo provides firmware update management for racks as well as arbitrary groups of trays in racks, following predefined or customized firmware update operation sequences. The selected rule determines component ordering, verification, and any power cycles needed for activation.

See [Rack and Tray Firmware Updates](../operations/firmware-updates/rack-component-firmware.md)
for request parameters, default sequencing, authentication, and task monitoring.

</Step>

</Steps>

## REST API

Use Rack endpoints for rack inventory, validation, and bringup, and Domain
endpoints for domain inventory, power, and firmware operations. See
[Flow inventory queries](../operations/flow/overview.md#inventory-queries)
for component inclusion and list ordering.

### Interpreting Rack Operation Status

Rack responses expose `operationStatusDetails.trayCountsByType` alongside
`operationStatus`. The details contain `compute`, `nvSwitch`, and `powerShelf`
counts, each split into `ready`, `inUse`, `initializing`, `error`, `deleting`,
and `unknown`, including zeros. These are counts of participating, non-deleted
tray inventory records, not tasks or expected devices. `operationStatusDetails`
is `null` when the upstream supplies no counts.

The aggregate uses the same inventory snapshot, with priority
`Unknown > Error > Initializing > Deleting > InUse > Ready`. A type with no
records contributes zero counts; a rack with no participating records is
`Unknown`. Missing or unrecognized tray status counts as `unknown`. Counts do
not prove inventory freshness or expected-inventory completeness; use
validation to investigate missing hardware. Details do not require
`includeComponents=true`.

### Read Installed and Expected Firmware

<Note>
In v2.5.0, you can submit rack and tray firmware updates with `PATCH`.
The following `GET` commands require the
[tray firmware read](https://github.com/dsx-ai-factory/infra-controller/pull/10176)
or [rack firmware read](https://github.com/dsx-ai-factory/infra-controller/pull/10494).
</Note>

Use the tray read to check a compute tray, NVLink switch, or power shelf.
Use the rack read to see which members reported firmware and which trays an
outstanding firmware task selected. Both reads are passive.

Configure `nicocli` with the owning Infrastructure Provider organization in
`api.org` and use Provider Admin credentials for that organization. The site
must have Flow enabled. See [CLI configuration](nicocli-reference.md#configuration)
and [authentication](nicocli-reference.md#authentication).

Set the following variables from inventory before running the commands.

- `SITE_ID` is the site's UUID, the `id` in the [site list](api:GET/v2/org/:org/nico/site).
- `TRAY_ID` is the component's `id` or its BMC or PMC MAC address from
  `bmcs[].macAddress` in the [tray list](api:GET/v2/org/:org/nico/tray).
  The selector must identify one tray. You can use its MAC before it has a managed ID.
- `RACK_ID` is the external `id` in the [rack list](api:GET/v2/org/:org/nico/rack).
  Preserve its exact spelling and capitalization.

```bash
nicocli tray firmware-state get --site-id "$SITE_ID" -- "$TRAY_ID"
nicocli rack firmware-state get --site-id "$SITE_ID" -- "$RACK_ID"
```

#### Read a Tray's Firmware and Update Status

Look in `actual.entries` for the live inventory. Each entry contains the
installed `component.version` when the reader supplies one. The Core compute
backend reads through Redfish, including for standalone compute. RMS can
read compute trays, NVLink switches, and power shelves.

On a successful expectation read, `desired.host.entries` gives the effective
defaults for the host model, including overrides, or `desired.comparisons`
gives the results for selectors in the rack profile's firmware object.
A comparison can describe several devices. It cannot identify one physical
inventory entry or confirm which image is active.

Core reports current work, saved requests, and observed backend jobs in
`operations.actions`. Flow lists outstanding tasks that selected the tray in
its current rack in `operations.tasks`. A task's `requestedTargets` records
the firmware the caller requested. For example, `ConfiguredDefault` means
the caller selected the configured default without supplying a version.

NICo reads actions and tasks independently. A `Running` task can still be
waiting for a prerequisite, and a job listed beside it can belong to other
work. Look up the task ID in the same site for its report and final status,
including after a `Succeeded`, `Failed`, or `Terminated` task leaves this list.
See [Monitor and Cancel Tasks](../operations/firmware-updates/rack-component-firmware.md#monitor-and-cancel-tasks).

#### Read Rack Coverage and Task Selections

At rack level, `actual` and `desired` each count collection availability.
`reporting` counts returned collections, including empty inventories and
inventories with failed entries. `unsupported` counts unsupported component
types or backend reads. Other missing collections count as `unavailable`.
These three counts add up to `total`. In a rack containing only two switches,
both can report installed inventory while just one reports expectations.

Each current member in `components` has the same `actual`, `desired`, and
`operations.actions` fields as a tray, even when its managed ID is missing.
Its `operations.tasks` entries contain just the task IDs. The rack lists
each task once in `operations.tasks`.
A task's `targets` can include a member that has since moved or been removed.
Check `targetsError` when NICo cannot resolve the selection to external IDs.

A compute tray can restart after an NVOS update even when the firmware task
selected only a switch. Check the task report for restart steps.
See [Compute Restart After NVOS Updates](../operations/firmware-updates/rack-component-firmware.md#compute-restart-after-nvos-updates).

#### Interpret Missing Results

Check the error next to the data you need, even on HTTP 200.

- A tray read by MAC before Core linkage can return `id: null` and
  `NotLinked` in `actual.error`, `desired.error`, and
  `operations.actionsError.read`. Tasks can still appear if the tray belongs
  to a rack. A tray without a rack reports
  `operations.tasksError: NotLinked`.
- `ManifestUnavailable` in `desired.error` can leave installed versions
  readable. An error on an individual `actual.entries` item leaves healthy
  entries available. An empty inventory with `actual.error: null` is a
  successful read. A missing reader or Core result can report `Unsupported`
  for one section. HTTP 501 means Flow or the site proxy explicitly reports
  that the method is unavailable.
- More than 256 outstanding firmware tasks across the rack gives
  `operations.tasksError: LimitExceeded`, even for one tray. For a task
  waiting for admission, more than 256 nonterminal tasks of any type can
  give `waitingContext.error: LimitExceeded`. The firmware task is still listed.
- An oversized reply can also lose waiting context. A tray reply can then lose
  target IDs or its task list, with `LimitExceeded` on the affected field.
  HTTP 429 can mean throttling or that the reply is still too large. Back off
  for throttling. For an oversized rack, read the supported trays individually.
- A section can report `DeadlineExceeded` while others succeed. HTTP 504
  means the request itself timed out. If a tray lookup returns HTTP 412,
  check that Flow is enabled and that the ID or MAC identifies just one tray.

See the rack and tray endpoint references below for backend availability,
field definitions, and the full set of HTTP responses.

### Rack Endpoints

- [GET /v2/org/{org}/nico/rack](api:GET/v2/org/:org/nico/rack): Retrieve all racks in the specified site.
- [GET /v2/org/{org}/nico/rack/{id}](api:GET/v2/org/:org/nico/rack/:id): Retrieve a rack with the specified ID.
- [GET /v2/org/{org}/nico/rack/validation](api:GET/v2/org/:org/nico/rack/validation): Validate components of all racks in the specified site by comparing the expected inventory data to the actual inventory data.
- [GET /v2/org/{org}/nico/rack/{id}/validation](api:GET/v2/org/:org/nico/rack/:id/validation): Validate components of the specified rack by comparing the expected inventory data to the actual inventory data.
- [GET /v2/org/{org}/nico/rack/{id}/power](api:GET/v2/org/:org/nico/rack/:id/power): Provider admins can compare actual and desired power and inspect outstanding tasks. Use the external rack ID and the required `siteId` query parameter. The provider must own the Site. If Flow is disabled, the request returns HTTP 412.
- [PATCH /v2/org/{org}/nico/rack/power](api:PATCH/v2/org/:org/nico/rack/power): Control power of explicitly named racks in the site.
- [PATCH /v2/org/{org}/nico/rack/{id}/power](api:PATCH/v2/org/:org/nico/rack/:id/power): Control power of the specified rack.
- [GET /v2/org/{org}/nico/rack/{id}/firmware](api:GET/v2/org/:org/nico/rack/:id/firmware): [Requires a newer build than v2.5.0](#read-installed-and-expected-firmware). Retrieve firmware details for current rack members and outstanding firmware tasks for the rack.
- [PATCH /v2/org/{org}/nico/rack/firmware](api:PATCH/v2/org/:org/nico/rack/firmware): Update firmware on explicitly named racks in the site.
- [PATCH /v2/org/{org}/nico/rack/{id}/firmware](api:PATCH/v2/org/:org/nico/rack/:id/firmware): Update firmware on the specified rack.
- [POST /v2/org/{org}/nico/rack/bringup](api:POST/v2/org/:org/nico/rack/bringup): Bring up explicitly named racks in the site.
- [POST /v2/org/{org}/nico/rack/{id}/bringup](api:POST/v2/org/:org/nico/rack/:id/bringup): Bring up the specified rack.
- [GET /v2/org/{org}/nico/rack/{id}/task](api:GET/v2/org/:org/nico/rack/:id/task): Retrieve all tasks for the specified rack.
- [GET /v2/org/{org}/nico/task/{id}](api:GET/v2/org/:org/nico/task/:id): Retrieve the status of the specified task.
- [POST /v2/org/{org}/nico/task/{id}/cancel](api:POST/v2/org/:org/nico/task/:id/cancel): Cancel the specified task.

Batch power, firmware, and bringup requests require a nonempty `filter.names`
list. Omitted, null, or empty filters are rejected before task creation.
To operate on every rack in a Site, list every intended rack name.

For task status, interruption, and retry guidance, see
[task completion and recovery](../operations/flow/overview.md#task-completion-and-recovery).
In builds with Domain-based maintenance, Core uses a separate [persisted compute reboot barrier](../architecture/state_machines/nvlink_domain.md#powersequence).
An on-demand Core NVOS activity alone does not select that barrier.

### Tray (Rack Component) Endpoints

<Warning title="Before decommissioning a tray">
Decommissioning resets hardware and removes managed credentials. For a
[compute host](../decommissioning/hosts.md), release any Instance and verify
that every attached DPU supports BFB installation through Redfish. For an
NVSwitch or power shelf, the rack must have no assigned hosts. An NVSwitch
also requires the RMS backend.

HTTP 202 confirms acceptance. The request returns no Flow task. Check the
Machine or Core component state for completion, including after a timeout,
before retrying or releasing the hardware.
</Warning>

- [GET /v2/org/{org}/nico/tray](api:GET/v2/org/:org/nico/tray): Retrieve all trays and their health snapshots in the specified site.
- [GET /v2/org/{org}/nico/tray/{id}](api:GET/v2/org/:org/nico/tray/:id): Retrieve a tray and its health snapshot with the specified ID.
- [POST /v2/org/{org}/nico/tray/{id}/decommission](api:POST/v2/org/:org/nico/tray/:id/decommission): Provider admins can decommission a `Ready` tray at a Registered Site their provider owns. Supply the Core tray ID in the path and `siteId` in the request body.
- [GET /v2/org/{org}/nico/tray/validation](api:GET/v2/org/:org/nico/tray/validation): Validate all or selected trays in the site by comparing the expected inventory data to the actual inventory data.
- [GET /v2/org/{org}/nico/tray/{id}/validation](api:GET/v2/org/:org/nico/tray/:id/validation): Validate the specified tray by comparing the expected inventory data to the actual inventory data.
- [GET /v2/org/{org}/nico/tray/{id}/power](api:GET/v2/org/:org/nico/tray/:id/power): Retrieve the actual power state, stored desired power policy, tracked power actions, and outstanding power tasks for the specified tray.
- [PATCH /v2/org/{org}/nico/tray/power](api:PATCH/v2/org/:org/nico/tray/power): Control the power of all or selected trays in the site.
- [PATCH /v2/org/{org}/nico/tray/{id}/power](api:PATCH/v2/org/:org/nico/tray/:id/power): Control the power of the specified tray.
- [GET /v2/org/{org}/nico/tray/{id}/firmware](api:GET/v2/org/:org/nico/tray/:id/firmware): [Requires a newer build than v2.5.0](#read-installed-and-expected-firmware). Retrieve installed and expected firmware, actions, and outstanding firmware tasks for the specified tray.
- [PATCH /v2/org/{org}/nico/tray/firmware](api:PATCH/v2/org/:org/nico/tray/firmware): Update the firmware on all or selected trays in the site.
- [PATCH /v2/org/{org}/nico/tray/{id}/firmware](api:PATCH/v2/org/:org/nico/tray/:id/firmware): Update the firmware on the specified tray.

### NVLink Domain Endpoints

In v2.5.0, use the rack group ID for REST operations. REST supports Domain
reads, but deletion requires the [Core Admin CLI](../provisioning/expected-inventory.md#nvlink-domain-declarations)
and the declaration UUID. Wait for the declaration to disappear before
reusing its positions. Core does not create default Domains in v2.5.0.

- [GET /v2/org/{org}/nico/domain/nvlink](api:GET/v2/org/:org/nico/domain/nvlink): Retrieve NVLink Domains in the specified Site.
- [GET /v2/org/{org}/nico/domain/nvlink/{id}](api:GET/v2/org/:org/nico/domain/nvlink/:id): Retrieve an NVLink Domain by its ID.
- [DELETE /v2/org/{org}/nico/domain/nvlink/{id}](api:DELETE/v2/org/:org/nico/domain/nvlink/:id): Ask NICo Core to delete an NVLink Domain. Requires [Core-backed REST Domains](https://github.com/dsx-ai-factory/infra-controller/pull/10393).
- [PATCH /v2/org/{org}/nico/domain/nvlink/power](api:PATCH/v2/org/:org/nico/domain/nvlink/power): Control power for explicitly selected NVLink Domains.
- [PATCH /v2/org/{org}/nico/domain/nvlink/{id}/power](api:PATCH/v2/org/:org/nico/domain/nvlink/:id/power): Control power for one NVLink Domain.
- [PATCH /v2/org/{org}/nico/domain/nvlink/firmware](api:PATCH/v2/org/:org/nico/domain/nvlink/firmware): Update firmware for explicitly selected NVLink Domains.
- [PATCH /v2/org/{org}/nico/domain/nvlink/{id}/firmware](api:PATCH/v2/org/:org/nico/domain/nvlink/:id/firmware): Update firmware for one NVLink Domain.

#### Remove a rack group with default Domains enabled

The following procedure applies to builds with [default Domain reconciliation](https://github.com/dsx-ai-factory/infra-controller/pull/9682)
and [Domain-based rack maintenance](https://github.com/dsx-ai-factory/infra-controller/pull/10389).

Deleting a Domain releases its member trays. A Domain in maintenance first
withdraws the device requests that have not started. Core does not cancel
submitted backend jobs or wait for them to finish, and a replacement Domain can
submit new jobs to the same racks while they run. Before any replacement
Domain, default or declared, can start on those racks, let the running backend
jobs finish. Disabling `managed_domain` only stops Core from creating the
default Domain. When `managed_domain` is enabled, which the
`nico-api` Helm chart sets by default, Core then creates a new default Domain
for an eligible rack group: every Compute and Switch member has a `position`,
every rack with a Switch also has a Compute member, and no rack belongs to
another group. See
[Managed Domain creation](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#managed-domain-creation)
for the full conditions.

Core rejects removing a rack group while any Domain references it, including
its default Domain. To remove a rack group:

1. Set the effective `managed_domain` value to `false` and restart Core.
   If you use `managedDomain: false` in the `nico-api` chart, also update or
   remove any site configuration or `CARBIDE_API_MANAGED_DOMAIN` environment
   override that enables it. Existing Domains remain until you delete them.
1. Delete the rack group's Domains and wait until their deletion completes.
1. Remove the rack group.
1. Restore the previous `managed_domain` value and restart Core, so other
   eligible rack groups keep receiving default Domains.

### Switch Factory Reset

Provider Admins can submit a switch reset through
[POST /tray/{id}/factory-reset](api:POST/v2/org/:org/nico/tray/:id/factory-reset)
or reset an NVLink Domain's switches through
[POST /domain/nvlink/{id}/factory-reset](api:POST/v2/org/:org/nico/domain/nvlink/:id/factory-reset).
For a Domain reset, use the Domain ID that the Core `nvlink-domain` CLI or the
[REST Domain inventory](api:GET/v2/org/:org/nico/domain/nvlink) returns. To
verify the switch membership, check the `componentId` of each `Switch` entry in
the Domain's `members`.

Both endpoints require `siteId`, a Registered Site that belongs to the provider,
and ingested switches. The case-sensitive `target` is required and has no default.
Use `nvos` to clear NVOS configuration and reboot the selected switches, or
`sdn` to restore SDN configuration to factory defaults.

A Domain reset targets every switch in the Domain and returns one task per
affected rack. The disruptive-operation readiness checks cannot be overridden.
Flow rechecks rack readiness before submitting each switch reset. If this
check fails, Flow skips that switch and the remaining switches in that rack
task. Flow continues observing accepted resets, which can still complete, and
reports the rack task as failed. After submission, reset outcome polling does
not recheck rack readiness. Plan to restore configuration and re-ingest the
switches as needed.

The following request body selects an NVOS reset:

```json
{
  "siteId": "550e8400-e29b-41d4-a716-446655440000",
  "target": "nvos"
}
```

HTTP 202 means tasks were created. Monitor the returned tasks to completion;
the reset operation does not automatically restore configuration. Failures
before a reset is submitted can appear in the task message without detailed
stage reports. Consult the endpoint references for target-specific reset and
observation behavior. After a timeout or uncertain submission, inspect existing
tasks and the switch before submitting another reset.
