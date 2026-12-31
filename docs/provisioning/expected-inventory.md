# Expected Inventory

Expected inventory declares the hardware NICo should discover and manage. It is
not a report of discovered hardware or confirmation that a device is ready.
Use it to reconcile DCIM records with NICo before discovery, and to maintain
device identity and placement as equipment changes.

## Resources and relationships

All five resources are scoped to a Site. The linked API references define their
request fields, validation constraints, permissions, and responses.

| Resource | Purpose | Identity supplied by the operator |
| :------- | :------ | :-------------------------------- |
| [Expected Machine](api:POST/v2/org/:org/nico/expected-machine) | Declare a compute host, its management access, and optional rack placement. | BMC MAC address and chassis serial number. |
| [Expected Switch](api:POST/v2/org/:org/nico/expected-switch) | Declare a switch, its BMC and NVOS management information, and optional rack placement. | BMC MAC address and switch serial number. |
| [Expected Power Shelf](api:POST/v2/org/:org/nico/expected-power-shelf) | Declare a power shelf, its management access, and optional rack placement. | BMC MAC address and shelf serial number. |
| [Expected Rack](api:POST/v2/org/:org/nico/expected-rack) | Declare a physical rack and its descriptive metadata. | Site-unique external rack identifier. |
| [Expected Rack Group](api:POST/v2/org/:org/nico/expected-rack-group) | Declare topology and the racks and devices belonging to a group. | Site-unique external group identifier. |

Rack groups describe membership; they do not create the individual machine,
switch, power-shelf, or rack records. Each group member has a component type,
manufacturer, opaque external device identifier, and an optional rack-unit (U)
`position`. Supply an integer from 0 through 4294967295 when known. If omitted
or null, the member is returned with `position: null`.
Upgrade both the REST API and the site's Core service before sending declarations
that omit a member's position or set it to null.

If your Go SDK client previously passed the position as a fourth argument to
`NewExpectedRackGroupMemberRequest`, call the constructor with just the type,
manufacturer, and ID. For a known position, call `SetPosition(u)` on the
returned member request, including `SetPosition(0)` for U0.

In an otherwise valid PATCH request, omit `racks` or set it to `null` to preserve
membership. An array replaces the full list. An empty array clears the list when
[NVLink Domain dependencies](#nvlink-domain-declarations) permit.

Preserve the declared rack and member ordering and use consistent identities
across DCIM records. A group cannot contain duplicate rack IDs or duplicate
device identity tuples.

<Note>
In v2.5.0, [declare NVLink Domains explicitly](#nvlink-domain-declarations).
Keep each rack in only one group. Core does not enforce that restriction
across groups in v2.5.0. The ownership check, `managed_domain` setting,
and automatic creation described below require
[default Domain reconciliation](https://github.com/dsx-ai-factory/infra-controller/pull/9682).
</Note>

With the ownership check, Core rejects a create or membership update that would assign the same rack to two groups. If a bulk
replacement assigns a rack to more than one group, Core rejects the entire
replacement and preserves the existing inventory. This rule applies even when
`managed_domain` is disabled.

With `managed_domain` enabled, Core derives NVLink Domain slots from the declared
positions: in each rack, the lowest Compute `position` is slot 1. Declare the
rack's full layout with a `position` on every Compute and Switch member. Core
treats the declaration as the source of truth and does not check it against the
hardware, so partial declarations can unexpectedly shift slot assignments. See
[Managed Domain creation](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#managed-domain-creation).

The [position backfill script](https://github.com/dsx-ai-factory/infra-controller/pull/10393)
is unavailable in v2.5.0. On builds that include it, run
[`scripts/backfill-rack-group-positions.py`](https://github.com/dsx-ai-factory/infra-controller/blob/main/scripts/backfill-rack-group-positions.py)
against the Core database for groups declared without positions. In each rack, it assigns the sorted slot numbers of
the discovered compute trays and switches to the rack's Compute and Switch
members by type, writing each position as the slot number plus `--base`
(default `10`, the GB200 NVL72 layout). It skips and reports a rack whose
member counts do not match its discovered trays, whose trays lack a slot
number, whose trays of the same type share a slot number, whose lowest compute
slot is not 1, whose planned positions Core could not turn into Domain members,
or whose members are already partly positioned. It prints the plan and writes
only with `--apply`. Run it with `--help` for the full options.

With `managed_domain` enabled, applying positions can trigger default Domain
creation and [automatic maintenance](../architecture/state_machines/nvlink_domain.md#maintenance),
including firmware updates and compute reboots. Review the plan and schedule
the apply step for your maintenance window.

Component rack placement is optional, so non-rack hosts do not need a synthetic
rack or group. For rack-managed equipment, keep the component's rack association
and physical placement consistent with the group declaration. The REST record
UUID is distinct from an external rack/group identifier, a BMC MAC address, or
a hardware serial number; use the identifier required by each endpoint.

### NVLink Domain declarations

Core NVLink Domain declarations claim tray positions within a RackGroup. They
are managed through the [NVLink Domain CLI](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/nvlink-domain/nvlink-domain.md),
separately from expected inventory. Use the UUID returned by the CLI to
inspect or delete a declaration through Core.

In v2.5.0, the [REST Domain inventory](api:GET/v2/org/:org/nico/domain/nvlink)
uses the rack group ID. With [Core-backed REST Domains](https://github.com/dsx-ai-factory/infra-controller/pull/10393),
REST uses the Core Domain ID. That ID is the generated UUID for a CLI
declaration or the rack group ID for a default Domain. IDs are case-sensitive.

A declaration requires an existing group and at least one distinct
`rack_index:slot_index:component_type` position. Use a zero-based rack index and
the planned slot index. Both indexes are unsigned 32-bit integers. Use the
case-sensitive component type `Compute` or `Switch`. Each position must be
unclaimed in that rack group for its component type. Verify the positions
against the rack topology before creating the declaration. The create RPC
records the positions and initializes the Domain controller in `Created`.
Member discovery runs asynchronously in the controller. A successful create
response does not confirm that members have been found or physical NVLink
connectivity has been validated.

While a declaration references a group, the group's `racks` field cannot change
and the group cannot be deleted. These restrictions remain while deletion is
pending. Core also blocks site-wide RackGroup replacement or deletion while any
declaration exists, even if a replacement would retain the referenced group.

A deletion request does not confirm that positions have been released. Legacy
declarations without controller state are removed immediately. For Domains in
`Created` or `Discovering`, the controller removes the declaration and releases
its positions on reconciliation. In v2.5.0, a deletion request after the
Domain reaches `Maintenance` can leave it waiting in `Deleting`. Do not
reuse positions while the declaration still exists.

Use `nico-admin-cli nvlink-domain show <ID>` to check for removal. The error
`nvlink_domain not found: <ID>` confirms that the declaration has been removed.
Wait for all declarations referencing the group to be removed before changing
its `racks` or deleting the group. For site-wide RackGroup replacement or
deletion, all Domain declarations for the Site must have been removed.

## Rack profile selection

A rack profile holds the per-rack settings Core needs for rack operations:
product family, hardware topology, per-role vendor and expected component
counts, and the optional firmware manifest. Profiles are defined in the
`[rack_profiles]` table of Core's site configuration, not through the REST API.
See [RMS Configuration](../configuration/rms.md#rack_profiles--node-descriptors-and-firmware-source)
for the fields.

**You cannot choose the profile in a REST request.** `rackProfileId` in the
Expected Rack create request is deprecated and ignored. Core finds the one
Expected Rack Group that lists the rack and derives the profile ID from that
group's declaration:

```text
<TOPOLOGY>_<VENDOR>[_NO_POWERSHELF]
```

| Part | Source |
| :--- | :----- |
| `TOPOLOGY` | The group's `topology`, upper-cased. When `protocol` is exactly `NVLINK_V6`, a `gb<digits>_` or `GB<digits>_` prefix is rewritten to `vr_` first, and Core logs a warning. Omitted protocol and other spellings do not trigger this rewrite. |
| `VENDOR` | `WIWYNN`, `LENOVO`, or `SMC` when any member of the rack has exactly that manufacturer name (case-insensitive, so `Lenovo Group` does not match; `Supermicro` counts as `SMC`), checked in that order. Otherwise `NVIDIA`. |
| `_NO_POWERSHELF` | Appended when the rack declares no `PowerShelf` member. |

For example, a `gb200_nvl72r1_c2g4` group whose `protocol` is omitted (or is
anything other than exactly `NVLINK_V6`) and whose members are all NVIDIA and
include power shelves yields `GB200_NVL72R1_C2G4_NVIDIA`. The same group without
power shelves yields `GB200_NVL72R1_C2G4_NVIDIA_NO_POWERSHELF`. With protocol
`NVLINK_V6`, the first ID becomes `VR_NVL72R1_C2G4_NVIDIA`.

Because the profile comes from the rack group, check these before you declare it:

- Any member with a Wiwynn, Lenovo, or Supermicro/SMC manufacturer makes the
  whole rack derive that vendor's profile, even if the other members are NVIDIA.
- `topology` and the presence of a `PowerShelf` member can change the ID.
- Compute the ID from the table above and confirm it exists before creating
  the group's racks.

Core rejects the create request with `InvalidArgument` when:

- no group, or more than one group, contains the rack;
- the rack has no `Compute` member or no `NVSwitch` member, or a member's
  manufacturer is blank;
- the derived ID has no entry under `[rack_profiles]`
  (`derived rack profile is not configured`).

Core stores the derived profile and group with the Expected Rack. A later PATCH
updates metadata only and keeps both. To select a different profile ID for an
Expected Rack, correct the group declaration and recreate the Expected Rack.
This procedure changes the declaration; it is not a hardware re-ingestion
procedure. Observe the [Domain declaration restrictions](#nvlink-domain-declarations)
before changing group membership.

The Helm chart ships default profiles for the GB200, GB300, and VR NVL72 topologies
(for example `GB300_NVL72R1_C2G4_LENOVO` and `GB200_NVL72R1_C2G4_WIWYNN`), most
with a `_NO_POWERSHELF` form. The vendors shipped differ by topology, so check
the list for your derived ID. List the profiles the running Core has loaded,
and show the one assigned to a rack:

```bash
nico-admin-cli rack profile list
nico-admin-cli rack profile show <RACK_ID>
```

`rack profile show` reads the operational rack record, which creating an
Expected Rack does not create. If it returns `not found`, read `rackProfileId`
from the Expected Rack REST response instead.

### When no shipped profile matches

Work from the derived ID, because that is the only name Core will look up:

1. Declare the group, then compute the ID from the table above.
1. If a profile with that ID exists, compare its per-role vendors and component
   counts with the hardware. Core does not derive those settings from the
   declared member counts. Reuse the profile if its settings match. If they
   differ, override the fields that need to change in the site configuration.
1. If the derived ID is absent, add a profile under `[rack_profiles."<DERIVED_ID>"]`
   in the site configuration. Use the exact derived ID, including case and the
   `_NO_POWERSHELF` suffix, with `product_family`, `rack_hardware_topology`,
   and `rack_capabilities` for all three roles. Use the
   [RMS configuration examples](../configuration/rms.md#examples) as a template.
   Replace the example profile ID in every TOML table header with your exact
   derived ID, quoted as a single key, for example
   `[rack_profiles."RACK.V1_NVIDIA_NO_POWERSHELF".rack_capabilities.compute]`.
   Set the vendors and component counts to match your hardware, including
   `rack_capabilities.power_shelf.count = 0` when there are no power shelves.
   Site configuration merges over the shipped profiles per key, so you
   can also override a shipped profile's vendor or counts without copying the
   rest.
1. Roll out the configuration, then create the Expected Racks.

An override changes the shared profile entry, not an individual rack's settings.
Check other racks using the same profile ID before changing its vendors or counts.

The vendor segment can only be `WIWYNN`, `LENOVO`, `SMC`, or `NVIDIA`. A rack
from any other manufacturer derives the `NVIDIA` form of its topology. If its
hardware differs from that profile, such as a different compute vendor for RMS,
override `rack_capabilities.<role>.vendor` on that profile in site
configuration; a new vendor segment requires a Core change. RMS validates the
vendor and product-family combination when a request is made.

## Prepare and register inventory

### Map DCIM identities to REST fields

| DCIM value | REST field | Use |
| :--------- | :--------- | :-- |
| Target NICo Site UUID | `siteId` | Scope each request to the intended Site. |
| External group identifier | `rackGroupId` | Identify the Expected Rack Group within the Site. |
| External rack identifier | `racks[].rackId` in a group; `rackId` on a rack or component | Use the same external rack identity across declarations. |
| Device role, manufacturer, and external identifier | Group member `type`, `manufacturer`, and `id` | Use REST role names `Compute`, `NVSwitch`, or `PowerShelf`; these members do not create component records. |
| Rack-unit position | Group member `position` | Physical U position, not a Domain slot index; see the position requirements above. |
| BMC MAC and device serial | `bmcMacAddress` and `chassisSerialNumber`, `switchSerialNumber`, or `shelfSerialNumber` | Create the corresponding Machine, Switch, or Power Shelf record using its own schema. |
| REST response record UUID | `id` | Address individual REST GET, PATCH, and DELETE operations. Do not substitute the external rack or group ID. |

### Registration sequence

1. Select the Site and confirm API access and site connectivity. Individual
   creates and full replacements require a Registered Site. Prepare a
   complete DCIM source for each resource type you intend to reconcile.
1. Collect BMC MAC addresses, the appropriate serial numbers, management
   credentials, and physical placement. Include switch NVOS management
   information where applicable. Follow each create-request schema rather than
   using the same payload for all component types.
1. For rack-managed equipment, create the Expected Rack Groups before their
   Expected Racks. Each rack must belong to exactly one declared group and
   have at least one `Compute` and one `NVSwitch` member in that group. The
   [Expected Rack create request](api:POST/v2/org/:org/nico/expected-rack)
   does not let you select a profile. Core derives it from the group, so
   [confirm that the derived profile exists](#rack-profile-selection) before
   creating the rack. Then register its machines, switches, and power shelves.
   Register standalone machines without rack placement.
1. Read back the expected records and check their identities and associations
   against DCIM. A successful write confirms the inventory operation, not
   discovery or readiness of the hardware.

Keep credentials in a protected source and supply them through the supported
request fields. Expected-inventory REST responses do not return BMC or NVOS
passwords, so a GET export alone is not a complete recovery payload. Do not
assume an omitted credential will survive a full replacement.

See [Ingesting Hosts (REST API)](ingesting-hosts-rest-api.md) for host onboarding,
[Credential Sources](../configuration/credential-sources.md) for discovery
credentials, and [Configure Expected Machine Interfaces](expected-machine-interfaces.md)
for host interface declarations.

### Expected Rack request example

After declaring the complete group containing external rack `rack-01` and
configuring its derived profile, send
[`POST /v2/org/{org}/nico/expected-rack`](api:POST/v2/org/:org/nico/expected-rack)
with the following body. Replace `{org}` and `siteId` with your target values.
The Site must be Registered and the caller must have access to it.

```json
{
  "siteId": "f97df110-f4de-492e-8849-4a6af68026b0",
  "rackId": "rack-01",
  "name": "Rack 01"
}
```

Omit `rackProfileId`: it cannot select a profile. After a successful create,
read the response's `id`, `rackGroupId`, and `rackProfileId`. Use the returned
record UUID for `GET /v2/org/{org}/nico/expected-rack/{id}` and compare the
selected group and profile with the DCIM declaration. Registration of the
individual components is still required.

## Incremental changes and full replacement

Use the resource's individual create, update, and delete endpoints for additions
or corrections to a subset of inventory. PATCH omission and clearing rules are
field-specific; consult the update schema. Expected Machine also supports
[batch creation](api:POST/v2/org/:org/nico/expected-machine/batch) and
[batch updates](api:PATCH/v2/org/:org/nico/expected-machine/batch), which are
distinct from full-site replacement.

Use full replacement only when the submitted set is the complete desired
inventory for one resource type in one Site. Each request supplies a required
top-level `siteId` UUID and an array of create-request objects; every entry must
carry the same `siteId`. On success, entries not included in that set are
deleted, and an explicit empty array clears the resource's expected records for
the Site.

Paths below are relative to `/v2/org/{org}/nico`:

| Resource | Replacement endpoint | Array field |
| :------- | :------------------- | :---------- |
| Machine | [PUT /expected-machine/all](api:PUT/v2/org/:org/nico/expected-machine/all) | `expectedMachines` |
| Switch | [PUT /expected-switch/all](api:PUT/v2/org/:org/nico/expected-switch/all) | `expectedSwitches` |
| Power Shelf | [PUT /expected-power-shelf/all](api:PUT/v2/org/:org/nico/expected-power-shelf/all) | `expectedPowerShelves` |
| Rack | [PUT /expected-rack/all](api:PUT/v2/org/:org/nico/expected-rack/all) | `expectedRacks` |
| Rack Group | [PUT /expected-rack-group/all](api:PUT/v2/org/:org/nico/expected-rack-group/all) | `expectedRackGroups` |

Always supply the array explicitly. The rack endpoint also treats a missing or
`null` `expectedRacks` as empty; the other four endpoints reject missing or
`null` arrays. Null entries within an array are rejected.

Machine, switch, and power-shelf replacements accept at most 100 entries per
request. Do not split a complete set into successive replacement calls: each
successful call removes entries absent from that call, including entries from
earlier calls. Use incremental operations for sets larger than the replacement
limit.

When [replacing Expected Machines](api:PUT/v2/org/:org/nico/expected-machine/all),
include every physical interface declaration you want to retain. Omitting
`interfaces` or setting it to `null` or `[]` clears the physical interface
declarations, including nested Host BMC declarations. The API reference
describes the separate rules for retaining DPU loopbacks. The whole replacement
is rejected if it would remove an entry that the
[removal guard](#removing-expected-machines) blocks.

Resource types are updated through separate requests, not one cross-resource
transaction. Apply group declarations before racks, verify each response, and
read back the affected records after an error before deciding what to retry.
Use the `/all` routes for new integrations; root-level rack and rack-group PUT
routes are deprecated compatibility aliases.

Read back record UUIDs after a full replacement; do not treat it as an in-place
PATCH of existing records.

## Discovery and verification

NICo discovers and explores reachable management endpoints and associates them
with expected records. Correct inventory does not replace working management
networking, valid credentials, or supported hardware. Flow synchronizes expected
inventory and discovered state separately, so allow synchronization to complete
before treating a missing device as a permanent discrepancy.

Verify both the declaration and the observed result:

- Read the expected resource to confirm what NICo was told to manage.
- Check discovered machines or the [rack and tray inventory](../manuals/rack_level_admin.md#rest-api)
  to confirm which hardware is present. Use the
  [rack validation](api:GET/v2/org/:org/nico/rack/validation) and
  [tray validation](api:GET/v2/org/:org/nico/tray/validation) endpoints to
  identify missing, unexpected, or mismatched components. Inspect the
  reported differences alongside the total count.
- For a missing device, check the BMC identity, management-network reachability,
  and discovery credentials. For a mismatch, compare serial numbers and physical
  placement with DCIM before correcting the declaration or the installation.
- Check ingestion and health independently. Inventory agreement does not imply
  hardware health or completion of [rack bringup](../manuals/rack_level_admin.md#rack-level-operations).

See [Monitoring and Health](../operations/monitoring-health.md) for health
snapshots and [host onboarding troubleshooting](ingesting-hosts-rest-api.md#troubleshooting)
for discovery and ingestion failures.

## Removal and recovery

Use individual deletion for a selected expected record. To clear a resource
type for a Site, use its bulk deletion endpoint with the required `siteId` UUID
query parameter.

- [Delete all Expected Machines](api:DELETE/v2/org/:org/nico/expected-machine/all)
- [Delete all Expected Switches](api:DELETE/v2/org/:org/nico/expected-switch/all)
- [Delete all Expected Power Shelves](api:DELETE/v2/org/:org/nico/expected-power-shelf/all)
- [Delete all Expected Racks](api:DELETE/v2/org/:org/nico/expected-rack/all)
- [Delete all Expected Rack Groups](api:DELETE/v2/org/:org/nico/expected-rack-group/all)

Successful full replacement also removes records. An incomplete source can
remove valid expectations.

Expected-inventory deletion is not a hardware decommission, power-off, or wipe
request. Flow reconciles removed expectations, but removal is not evidence that
the physical device has stopped running. Follow the
[decommissioning procedures](../decommissioning/index.md) for hardware retirement,
separately from inventory cleanup.

For accidental removal, restore the intended declarations and credentials from
the authoritative source, using incremental operations or a complete replacement
set. Restore groups before dependent racks, then verify component records,
discovery, and health again. Read back REST identifiers after recreation rather
than assuming an old record UUID can be reused.

### Removing expected machines

<Warning>
In v2.5.0, Core can remove an Expected Machine even if its BMC MAC is still in
use. Before deleting, replacing, or clearing records, save the inventory and
verify which records to keep. Include every BMC MAC you want to retain in a
replacement. The [removal check and override](#version-compatibility) described
below are unavailable in v2.5.0.
</Warning>

By default, Core refuses to remove an Expected Machine if a machine owns an
interface with its BMC MAC, or if an explored endpoint exists at an address
assigned to an interface with that MAC. An explored endpoint at that address blocks removal
even if Site Explorer recorded it after a failed exploration attempt. This
applies to single deletion, site-wide deletion, and replacement that omits the
MAC. A replacement can retain the same BMC MAC under a different Expected
Machine ID. The check uses inventory recorded when Core checks the request.
Site Explorer can finish work that was already in progress.

When this guard refuses a REST request, REST returns `412 Precondition Failed`
and leaves the expected inventory unchanged. The response lists up to 10
blocking BMC MACs and gives the total count if there are more. If the list
is truncated, retry after addressing the listed MACs to check for remaining
blockers. A replacement or
site-wide deletion is rejected as a whole.

If a replacement omitted a machine you intend to keep, add its complete
declaration, including its BMC MAC, to the replacement set and retry.

For each machine you intend to remove, complete the applicable
[machine decommissioning or removal](../decommissioning/index.md). Have a site
administrator remove any remaining unowned explored endpoint before retrying.

Use Core admin CLI credentials for these steps. If you only have REST access,
ask a site administrator to run them. Refer to
[Connecting to nico-api](../manuals/nico-admin-cli.md#connecting-to-nico-api).

1. Find each blocking BMC MAC in the `MAC Address` column. Note the `Id` of
   each matching interface.

   ```bash
   nico-admin-cli -a <api-url> machine-interfaces show
   ```

1. List the addresses for each matching interface.

   ```bash
   nico-admin-cli -a <api-url> machine-interfaces show-addresses <interface-id>
   ```

1. Before deleting an explored endpoint for a BMC that is not ingested,
   confirm that no pre-ingestion firmware update or script is still running.
   Deleting the endpoint discards its pre-ingestion state. Refer to
   [Failures and retries](../operations/firmware-updates/pre-ingestion.md#failures-and-retries).
   Run the following command for each value in the `Address` column.

   ```bash
   nico-admin-cli -a <api-url> site-explorer delete --address <bmc-ip>
   ```

If no explored endpoint exists at an address, the command prints
`No explored endpoint found with IP <bmc-ip>` to stderr, exits successfully,
and changes nothing.

Core refuses to delete an endpoint if its address is assigned to a BMC
interface owned by an ingested machine, switch, or power shelf.

If Site Explorer still explores that BMC and records the endpoint
at the assigned address before the retry, Core refuses removal again.

#### Override the removal guard

To skip the removal guard in REST, set the `allowDeleteWithActualInventory`
query parameter to `true` on `DELETE /expected-machine/{expectedMachineId}`,
`PUT /expected-machine/all`, or `DELETE /expected-machine/all`. The parameter
defaults to `false`.

To set it to `true`, you need the Provider Admin role in the organization
named by `{org}`. That organization's Infrastructure Provider must own the
Site. For otherwise valid requests, REST returns `403 Forbidden` if the
caller lacks the Provider Admin role or the organization's Infrastructure
Provider does not own the Site. REST returns `400 Bad Request` if the
organization has no Infrastructure Provider configured, or if the
parameter is not a valid boolean. Neither error starts a workflow.

To intentionally skip the removal guard, pass `--allow-delete-with-actual-inventory`
to `nico-admin-cli expected-machine delete`, `replace-all`, or `erase`.
`DeleteExpectedMachine` and `ReplaceAllExpectedMachines` honor the flag for any
caller allowed to invoke them. Internal RBAC allows the admin CLI and Site
Agent roles to call either RPC. Erase with the override uses
`ReplaceAllExpectedMachines` with an empty list. Erase without the override uses
`DeleteAllExpectedMachines`, which always runs the guard. Refer to the
[Helm authorization guidance](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/PREREQUISITES.md#admin-client-certificates)
for how internal RBAC, Casbin, and `bypass_rbac` determine access. The `erase`
command still requires `--confirm`. The override does not delete a machine
or explored endpoint.

#### Version compatibility

The removal check and the override require a Core build that contains
[PR #10185](https://github.com/dsx-ai-factory/infra-controller/pull/10185).
Check each Core server directly with `nico-admin-cli --api-url <core-server-url> version`.
Confirm that the `git_sha` in the `carbide-api` result includes this change.
Use a CLI build that includes `--allow-delete-with-actual-inventory` to request
the override from the CLI.

The REST override requires REST API, Site Agent, and Core builds that support
it. An older REST API ignores `allowDeleteWithActualInventory` and sends the
request without the override.

If the Site Agent's schema predates the flag, its Temporal converter drops
the field on `DELETE /expected-machine/{expectedMachineId}` when the
converter accepts unknown fields. For `PUT /expected-machine/all` and
`DELETE /expected-machine/all`, the Agent's Core proxy discards the unknown
field. When Core receives a request without the override and the guard
finds a blocker, REST returns `412 Precondition Failed`.

Core builds that predate the guard remove expected entries without that check,
whether or not the caller requests the override.
