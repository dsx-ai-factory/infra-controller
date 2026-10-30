# Event Rules Usage Guide

This guide explains how to configure and operate Flow event rules through the
gRPC and REST APIs. For processing, persistence, deduplication, and claim-recovery
details, see [Event-Rule Architecture](event-rule-architecture.md). For exact
protobuf definitions, see the [gRPC API reference](grpc-api.md).

## Supported event type

| Event type | Producer | Built-in response |
|---|---|---|
| `hardware.leak.detected` | NICo leakage polling for racks, compute components, and NVSwitch components | Force-power-off affected components |

Flow rejects a syntactically valid but unregistered event type with
`InvalidArgument`. The v1 API does not provide a method to list supported event
types.

## Recommended workflow

1. Inspect the built-in rule for an inventory target.
2. Create a persisted rule. gRPC defaults to disabled when `enabled` is omitted;
   an explicit initial state is validated and persisted atomically.
3. Bind the rule to an existing rack or to the site.
4. Enable the rule.
5. Resolve the effective rule for the intended rack or component and verify
   its UUID.
6. Exercise the event producer only after that verification.

Rules and bindings can be prepared without changing event processing because
only enabled persisted rules participate in selection.

## Rule contract

A rule contains a UUID, name, description, enabled state, event type, and one
or more uniquely named actions.

Rule names are required, may contain spaces, must not have leading or trailing
whitespace, and are limited to 128 UTF-8 bytes. Action names are required
lower-snake-case identifiers such as `power_off_affected_components`.

The response field `read_only` identifies built-in rules:

- built-in rules have `read_only = true`, are always enabled, and cannot be
  mutated or bound; and
- persisted rules have `read_only = false`; gRPC creation defaults to disabled
  when `enabled` is omitted, while REST creation defaults to enabled.

Attempts to update, enable, disable, delete, or bind a built-in rule return
`FailedPrecondition`.

### Conditions

Each action can restrict matching by source resource kind, event severity, and
resolved component type:

- values within each list (`resource_kinds`, `severities`, or `component_types`)
  use OR semantics;
- different fields combine with AND semantics; and
- an omitted or empty protobuf list imposes no constraint. REST accepts omitted
  or null lists and rejects explicit empty lists.

`resource_kinds` accepts `EVENT_RESOURCE_TYPE_RACK` and
`EVENT_RESOURCE_TYPE_COMPONENT` (REST: `Rack` and `Component`). It describes the
source, independently of the action's target strategy. Use a Rack-only condition
for Rack leakage and a Component condition for component leakage. Component-type
conditions match only component sources; a Rack-only condition combined with
component types is rejected.

Conditions filter the selected policy's actions. If none matches, Flow records
the event without creating an action execution; it does not fall back to another
policy.

Resource-kind conditions are accepted by `CreateEventRuleWithState`. Deprecated
`CreateEventRule` and action replacements through `UpdateEventRule` reject this
field rather than discard it. Metadata updates through `UpdateEventRule` preserve
an existing resource-kind condition.

#### Stored format compatibility

New action writes use action schema version 2. Policy envelopes and execution
plans retain version 1. The decoder reads action versions 1 and 2; a v1 action
has no resource-kind restriction. No database migration or rewrite is needed for
existing rows. New writes, including captured policy snapshots and writes without
a resource-kind condition, use action v2. Readers limited to action v1 cannot
read these new policies or snapshots during a mixed-version rollout, despite
the version 1 outer envelopes.

An unsupported stored action, policy, or execution-plan version produces a typed
unsupported-version error. The error survives persistence-layer wrapping and is
returned as gRPC `FailedPrecondition` (REST HTTP 412), with the format and version
and guidance to use a compatible Flow version. Malformed data in a supported
format remains an internal error (REST HTTP 500). Earlier Flow binaries may
return an internal error for unsupported versions; action v2 records and
snapshots require a compatible binary when rolling back.

### Actions

| Action | Behavior | Standard service availability |
|---|---|---|
| `submit_task` | Resolves targets and submits one idempotent task per rack | Available |
| `noop` | Completes without an external side effect | Available |
| `send_alert` | Sends one idempotent alert | Rule creation is rejected unless an alert sender is supplied when the event-rule manager is assembled |

A `submit_task` action requires exactly one typed `TaskOperation`. The protobuf
contract supports power-control and firmware-control operations. Targets must
not be embedded in the operation; Flow derives them from the event and target
strategy.

`TaskOperation.rule_id` optionally selects an Operation Rule UUID for either
power or firmware work. Omission uses normal rule resolution. The selected UUID
is retained in the policy snapshot and execution plan, and forwarded to Task
submission. Flow checks existence at submission and uses the explicit rule instead of
normal operation-rule matching when executing the Task. An unavailable explicit rule never
falls back to a default. Policy creation validates the UUID without requiring
the referenced Operation Rule to exist yet. The UUID pins identity, not a
version of the Operation Rule definition.

REST exposes the same selector as `submitTask.operation.ruleId`, alongside
`powerControl` or `firmwareControl`. Its shared models are `APITaskOperation`,
`APIPowerControl`, and `APIFirmwareControl` in
[operations.go](../../api/pkg/api/model/operations.go).

Task conflict strategies are:

- `QUEUE`: queue the task behind conflicting work.
- `REJECT`: reject conflicting work. Task-submission errors are retryable under
  the event-rule execution policy.

For `hardware.leak.detected`, a `ForcePowerOff` power control operation with
`overrideReadinessCheck: true` uses preempting admission instead of either
configured strategy (`Queue` or `Reject` in REST). It can interrupt conflicting
work that `Queue` would otherwise wait for. The stored policy retains its
configured strategy. The configured strategy applies to other event types,
other operations, or when `overrideReadinessCheck` is `false` (the default).

An event-action execution is complete when the task manager accepts its task;
it does not wait for the task's Temporal workflow. The task has its own status
lifecycle. Trigger linkage is stored in the database but is not exposed by the
v1 `Task` response.

### Target strategies

| Strategy | Resolution |
|---|---|
| `SOURCE` | The inventory resource that produced the event: that component for a component event, or all known components in that rack for a rack event. |
| `COMPONENT` | Deprecated gRPC name for `SOURCE`, with the same numeric value and source-aware behavior. |
| `RACK` | All currently known components in the event component's owning rack or in the event rack. |
| `AFFECTED_COMPONENTS` | The targets chosen by the resolver for the event type. Without an event-specific resolver, this selects the event component or all currently known components in the event rack. |

For `hardware.leak.detected`, `AFFECTED_COMPONENTS` selects the leaking
component and components in the same rack with valid, strictly lower slot IDs.
A rack event selects all currently known components in the rack. See
[Target resolution](event-rule-architecture.md#target-resolution) for resolver
selection, failure behavior, and the limitations of this slot-based model.

### Source strategy compatibility

`SOURCE` expresses source-based intent independently of a policy's binding
scope. A site or rack policy can receive both component and rack events; Flow
resolves the concrete target from each event's inventory source kind. Rack
targets expand to their known components. An empty target set produces a
skipped execution with reason `no_targets`.

The REST event-policy value `Source` maps to gRPC `SOURCE` (number 1).
`Rack` maps to `RACK` (number 2), selecting all known components in the
event rack or the reporting component's owning rack. `AffectedComponents` maps
to `AFFECTED_COMPONENTS` (number 3).

The deprecated gRPC name `COMPONENT` remains an alias for value 1, preserving
existing generated client symbols and binary messages. It is declared before
`SOURCE` so default ProtoJSON output retains `EVENT_RULE_TARGET_STRATEGY_COMPONENT`,
which older clients recognize. ProtoJSON input accepts both names. Inside Flow,
value 1 is represented only as `TargetStrategySource`.

The persisted source strategy retains the `component` token. Readers that
support the stored action version normalize either `component` or `source` to
the internal source strategy. This token and the gRPC enum alias do not make
action v2 readable by older binaries: all new action writes require a decoder
that supports v2, even without resource-kind conditions. See
[Stored format compatibility](#stored-format-compatibility) for the version
requirements, including rollback. The `rack` and `affected_components` tokens
are unchanged, and previously materialized execution plans retain their
captured targets.

Value 1 intentionally gains rack-event support: a rack event now selects that
rack's known components instead of failing component-only target resolution.
Upgrade all event processors before relying on this behavior. On existing v1
data, older processors still interpret value 1 as component-only; they cannot
read new v2 actions. The built-in affected-components policy is unchanged.

### REST event policies and bindings

All paths in this section are relative to `/v2/org/{org}/nico`. Requests require
Provider Admin authorization, an owned Site, and Flow enabled on that Site.
The initial supported `eventType` is `hardware.leak.detected`; unsupported types
return 400. Site selection is required: `siteId` belongs in POST/PUT/PATCH bodies
and GET/DELETE query parameters.

| Method | Path | Contract |
|---|---|---|
| POST | `/event/policy` | Create a typed policy, enabled by default; return 201 with its UUID and definition. |
| GET | `/event/policy` | Catalog including built-in, disabled, and unbound policies. |
| GET | `/event/policy/{policyId}` | Read the complete definition and enabled state. |
| PATCH | `/event/policy/{policyId}` | Accept only `siteId` and required Boolean `enabled`. |
| DELETE | `/event/policy/{policyId}` | Delete an unbound persisted policy; bound policies return 409. |
| GET, PUT, DELETE | `/event/policy/binding/site` | Read, replace, or remove an explicit Site assignment. |
| GET, PUT, DELETE | `/event/policy/binding/rack/{rackId}` | Read, replace, or remove an explicit Rack assignment. |
| GET | `/event/policy/binding` | List explicit bindings with optional event-type, scope, Rack, and policy filters. |

An enabled unbound policy has no effect on selection. Create with
`enabled: false` when a staged workflow is needed. Each policy owns one event
type, and each Site or Rack has at most one assignment per event type.

REST policy creation limits descriptions to 1,024 UTF-8 bytes. The v1
`CreateEventRule` and `CreateEventRuleWithState` RPCs preserve support for longer
descriptions. Reading existing policies does not apply the REST creation limit.

Policy definitions cannot be edited through REST; create a new policy and
atomically replace the desired assignments. PUT takes `siteId`, `eventType`,
and `policyId`, returns the assignment, and preserves policy definitions and
enabled states. Replacing an assignment requires its current revision. Assigning
the same policy with a matching revision is a no-op. A shared policy
may be referenced by the Site and multiple Racks. Built-in policies are
read-only and cannot be explicitly assigned.

Each explicit binding includes a `revision` decimal string. Flow allocates a
positive signed-64-bit value from one PostgreSQL sequence shared by every binding
in the Site. Policy replacement and deletion/recreation allocate fresh revisions;
a no-op assignment and a policy enabled-state change preserve the revision.
Unrelated bindings keep their own stored revisions. Rollbacks can leave gaps, and
allocation order is not transaction commit order.

Binding DELETE requires query `expectedRevision` as well as `policyId`. After
request and scope validation succeeds, Flow checks both in the same transaction
as deletion. An existing binding with a different revision or policy returns
`409`; an empty slot returns `404`, even with a stale revision. This protects
replacements even when the policy changes A-to-B-to-A or the binding is deleted
and recreated with A.
The binding UUID can remain unchanged on replacement; the revision detects it.

PUT accepts optional body `expectedRevision`. Request, scope, and destination-policy
validation precede the binding precondition check. The destination policy must
exist, be persisted, and match `eventType`. A missing policy or event-type mismatch
returns `400` without modification, even if the binding is absent or its revision
has changed. After validation succeeds, a supplied, non-null revision must match
an existing binding, including for a no-op assignment. A changed or absent binding
then returns `409` without modification. Omission or null creates only when the
slot is empty; an occupied slot then returns `409`, even for the same policy.
Rack mutations also require live inventory resolution before the binding check;
lookup failures can take precedence over a binding conflict or missing-slot result.
Use the revision returned by GET or the binding list;
it is a string so JSON clients preserve all 64 bits. For example:

```http
DELETE /v2/org/{org}/nico/event/policy/binding/site?siteId={siteId}&eventType=hardware.leak.detected&policyId={policyId}&expectedRevision=7
```

After a timeout, a GET is a snapshot and does not establish the pending mutation's
outcome. Retain the original revision and policy preconditions when retrying a
conditional mutation. An old DELETE cannot remove a newer binding; a repeat can
return `404` after deletion or `409` after replacement. Never automatically
substitute a newly read revision, which authorizes a different change. A no-op
PUT can succeed repeatedly with the same revision because it changes no state,
provided the request, scope, and destination policy still pass validation.
A conditional PUT to an empty slot returns `400` if the destination policy has
been deleted, and `409` if it still exists and passes validation. A creation retry
without a revision returns `409` for an occupied slot only after validation succeeds.
If the binding is deleted before a delayed creation or retry runs and the
destination policy and scope remain valid, that request can create it again.
Confirm the original attempt has finished before deleting the binding if
recreation is unwanted. An enabled-state PATCH can still overwrite
an intervening write when a delayed request or retry completes.

Upgrade Flow and the Site Agent before enabling revision-checked REST mutations.
REST DELETE uses `DeleteEventRuleBindingIfRevision`, which requires a positive
revision and returns `501` through REST on an older server. There is no fallback
to an unguarded deletion. The published `DeleteEventRuleBinding` RPC remains
available: omitted `expected_revision` preserves its legacy behavior, while a
provided positive revision is enforced by a supporting Flow server. Clients
requiring the revision guarantee must use the dedicated RPC.

Policy DELETE also requires an unbound-only deletion capability. REST uses
`DeleteEventRuleIfUnbound` without falling back to `DeleteEventRule`. A supporting
Site returns `204` for an unbound policy and `409` for a policy with bindings,
including a disabled policy, preserving the policy and bindings on conflict.
An older Site returns `501` without deleting either; upgrade Site services before
retrying. The original `DeleteEventRule` RPC remains available, but older Flow
versions implement it with cascading binding deletion and cannot provide this
guarantee.

Persisted policy names cannot be edited through REST and are unique within the Site, across event
types and enabled states. Matching is case-sensitive without normalization; names
must be nonempty, use valid UTF-8, have no leading or trailing Unicode whitespace,
and fit within 128 UTF-8 bytes. NUL bytes are rejected for creation, legacy renaming, and
exact-name filters. Built-in policies are outside this uniqueness constraint.

After request and policy-definition validation succeeds, POST returns `409` for
an occupied name, including identical retries and valid requests with a different
definition or enabled state. Invalid requests can return `400` before name lookup.
POST never modifies the existing policy. REST returns its UUID in `data.policyId`; Flow returns
`AlreadyExists` with a `google.rpc.ResourceInfo` detail whose `resource_type` is
`event_rule` and whose `resource_name` is the existing UUID. Retrieve the policy
and compare its definition and current enabled state before using it. A desired
state change requires an explicit PATCH. Deletion or a rename through deprecated
v1 `UpdateEventRule` releases the name; a delayed retry can create another policy
with a new UUID after the original was deleted or renamed.

After a creation timeout, query the policy list with the original exact `name`
and `siteId`, with `pageNumber=1` and without enabled or binding filters.
Identical GETs can join an earlier in-progress listing. Wait for a successful
response, then repeat the identical GET before using its result for recovery.
At most one persisted policy matches, and it precedes any matching read-only
built-ins, so the first page is sufficient. Ignore built-ins when identifying
the persisted policy. Before using its UUID, compare its definition and current
enabled state with the original request. Another caller may have created the
policy; even a full match does not establish that the original POST succeeded.
An absent match does not establish failure: the original POST may still commit.
A repeated POST cannot create a second persisted policy while that name is
occupied, but can create another after deletion or a legacy rename.
Do not retry automatically across deletion, legacy renaming, or name reuse.

Reading state does not cancel a mutation that is still in progress. See the
operation-specific `504` responses in [OpenAPI](../../openapi/spec.yaml).

Scoped binding GET and DELETE require query `eventType`; after request and scope
validation succeeds, a missing assignment returns 404, even when Flow would select
a fallback. DELETE also requires query `policyId`
and `expectedRevision`, and atomically checks both before removing the assignment.
After validation, an existing assignment to a different policy or revision returns
`409` and is preserved; an absent assignment returns `404`. DELETE
preserves the policy.
These reads do not resolve effective policies. Operations addressed by policy
UUID infer the event type and do not accept an additional selector.

The catalog accepts optional `name` (exact, case-sensitive), `eventType`,
`enabled`, and `bound` filters,
combined with AND. `bound=true` selects policies with at least one explicit
assignment; `bound=false` selects none; omission includes both. Every policy
appears once, independent of reference count. Built-in fallback use does not
count as an assignment. Ordering is persisted policies by UUID ascending,
followed by built-ins by UUID ascending (`ID_ASC`). Binding lists use `SCOPE_ASC`:
Site first, then canonical Rack UUID, event type, and binding UUID ascending.
A Rack binding reports its external inventory ID, or `null` when that ID is
unavailable. Site bindings also report `rackId: null`.

The binding collection accepts optional `eventType`, `scopeType` (`Site` or
`Rack`), `rackId`, and `policyId` filters, combined with AND. Omitted filters
include all explicit assignments, including disabled policies. A Rack filter
accepts its external inventory ID, including UUID-shaped external IDs, and
cannot be combined with Site scope. `policyId`, when supplied, must be a valid,
nonzero UUID; the zero UUID returns `400`. Valid filters with no matches,
including a valid, nonzero policy UUID with no bindings, return `200` with an empty list.
After request, scope, and destination-policy validation succeeds, scoped PUT without
a revision returns `201` on creation and `409` for an occupied slot. With a matching
revision it returns `200` on replacement or an unchanged assignment. Binding
UUIDs remain internal; scoped reads do not resolve inheritance. All REST Rack path
selectors and Rack filters use external inventory IDs; Flow resolves them to
internal UUIDs.

Each action has a lower-snake-case name, an optional typed condition, and exactly
one non-null `submitTask`, `sendAlert`, or `noAction` specification. Names are
unique within the policy. Unselected specifications are serialized as null.
`submitTask` contains `targetStrategy`, `onConflict`, an optional description,
and a typed power-control or firmware-control operation. Alert creation requires
a configured Flow alert sender. The [OpenAPI specification](../../openapi/spec.yaml)
defines all supported values, required fields, and action exclusivity constraints.

For example, the following body creates an enabled no-op policy without changing
selection until a binding references its returned UUID:

```json
{
  "siteId": "550e8400-e29b-41d4-a716-446655440000",
  "name": "Observe leakage",
  "eventType": "hardware.leak.detected",
  "actions": [
    {"name": "record", "noAction": {"reason": "Explicit no-op response"}}
  ]
}
```

Selecting an enabled no-op policy prevents fallback for that scope. Disabling a
policy instead permits fallback and does not cancel existing Tasks. This REST
surface has no pause/resume or bulk-cancellation endpoints.

### REST event handling and Tasks

`GET /event/handling` returns operational policy-handling results. Optional
`eventType`, `policyId`, and `rackId` filters combine with AND. Omitted event type
includes all supported types. `sourceType` (`Component` or `Rack`) and `sourceId`
must be supplied together to select an exact source. No source selector is
required when listing handlings more broadly.

For `sourceType=Component`, `sourceId` accepts an external component ID or BMC
MAC address and must resolve to exactly one component across all component types
in the Site's inventory. A component ID returned in a handling can be shared by
multiple components; using it as a filter returns HTTP `412` when ambiguous.
Use that component's unique BMC MAC address instead, for example
`sourceType=Component&sourceId=aa:bb:cc:dd:ee:ff`. The MAC must also resolve
uniquely. Adding `rackId` does not disambiguate the source: inventory resolution
does not use that filter, which applies to captured event records afterward.
For `sourceType=Rack`, use the external Rack ID, including UUID-shaped external
IDs.

Each record includes an opaque, stable handling `id`, the source and `eventType`,
captured policy UUID and matched actions, `status`, nullable diagnostic
`reason`, curated whole-handling `message`, Tasks with their IDs and statuses,
and `handledAt`. Flow computes the
result; REST does not reconstruct it from Task counts. An empty `tasks` array
can represent a failure, retry, skip, or no action.

`detectedAt` is the first accepted source observation time; it can precede
`handledAt` and is not necessarily the condition start time. Duplicate
observations preserve it. Older records or sources without this timestamp
return null. The handling `id` is preserved across retries and status updates;
it identifies the handling independently of its source resource. Execution UUIDs,
observation counts, and the original raw event payload remain internal or are not
retained.

Rack filtering on `/event/handling` first resolves the external `rackId` through
live inventory, then matches the captured source Rack UUID, including
component-origin events. Moving
a component later does not change membership. Retired (soft-deleted) or missing
Racks cannot be selected by external ID: the handling list returns HTTP 400 for
an unresolved `rackId`, even though captured rows remain.
Predecessor records without captured Rack context are excluded from Rack-filtered
results; their original Rack is never guessed from current inventory. Policy
filtering uses `events.applied_rule_id`, preserving membership after policy changes
or deletion.

`GET /task` lists ordinary and event-triggered Tasks. Use `eventType` and
`eventPolicyId` to select the triggering event's captured type and policy UUID,
independently of current policy existence, bindings, or enabled state. Use
`eventTriggeredOnly=true` for all event-triggered Tasks. Supplying either event
selector implies that restriction, even if the flag is false. The Event policy
UUID differs from the Task operation-rule UUID returned as `ruleId`.

Use `/rack/{id}/task` or `/tray/{id}/task` with the same optional event
filters to select Tasks targeting that Rack or Tray. This includes multi-target
Tasks that include the selected resource; it does not select the event's source.
Targets must remain resolvable in inventory; missing or retired targets return
HTTP 404. An ambiguous component identifier returns HTTP 412. Target IDs belong
in the path; `/task` does not accept `rackId` or `trayId` query parameters.

All selectors combine with AND. `activeOnly=true` selects Waiting, Pending, and
Running Tasks; REST represents Waiting and Pending as `Pending`. Terminal Tasks
are included by default. `includeReport=true` expands reports; otherwise they
are omitted. These options apply to all three Task list endpoints.

REST lists use `pageNumber` (default 1), `pageSize` (default 20, maximum 100),
and `X-Pagination`, containing `pageNumber`, `pageSize`, `total`, and `orderBy`.
Handling order is `HANDLED_AT_DESC` (handling time, then event UUID descending).
Tasks have fixed creation-time descending, then UUID descending ordering, and
return `orderBy: null`; `/task` does not accept an `orderBy` selector. Filtering
and ordering precede slicing; out-of-range pages retain the matching total.

Flow reads are `ListEventHandlings` and `ListTasks`. A present `event_filter`
restricts `ListTasks` to event-triggered Tasks, including an empty filter.
`applied_filters` acknowledges Rack, component, and event selectors after
applying them. REST requires a matching acknowledgement for event-filtered lists;
older Site Agents or Flow versions that discard them cause HTTP 412, without
exposing an unfiltered list. Upgrade both services to use these filters.
To retrieve handling history for one source, set `eventType`, `resourceType`,
and `resourceId` in the handling filter. Clients can cancel listed Tasks
individually.

### Handling result aggregation

Flow's overall status follows this precedence across all applicable actions:
`Failed` > `Retrying` > `Starting` > `Unknown` > `Running` > `Skipped` >
`Completed` > `NoAction`. Any failed or terminated Task makes the handling
`Failed`. Otherwise, failed actions dominate retries, and retries dominate
actions still being dispatched. Missing or duplicate matching executions,
unrecognized states, and completed submissions without their own Tasks produce
`Unknown`. Tasks from another action cannot satisfy a submission. While any
known action is still active, it takes precedence over skipped or completed
work. A partial skip becomes `Skipped` after other work completes; its message
states that one or more actions were skipped. No applicable actions, or only
completed no-op actions, produce `NoAction`. Alert actions can complete without
Tasks. When several actions are retrying, `AttemptFailed` takes precedence over
`AttemptInterrupted`, then `RetryScheduled`, independently of action ordering.

REST preserves Flow's generic `NoAction`, `Running`, and `Completed` names.
These describe handling progress, not the source's current condition or power state. Per-task statuses match the Task API:
`Waiting` maps to `Pending`, `Completed` maps to `Succeeded`, and unrecognized
values map to `Unknown`. Task ordering remains creation time then Task UUID
ascending, and an empty list is serialized as `[]`.

The gRPC handling response exposes aggregate status, reason, and message,
alongside the captured event, policy, and Tasks. Individual executions, attempt
counts, and retry schedules are internal processing details. Unspecified or
unrecognized aggregate statuses map to `Unknown` in REST without reconstructing
progress from Tasks. Human-readable messages are curated in Flow and never
include raw backend diagnostics.

REST policy creation rejects NUL bytes in policy descriptions, action text,
firmware target versions, and firmware sub-target names before dispatch. These
values cannot be persisted unchanged by PostgreSQL. Empty optional text remains
valid, and literal backslash sequences such as `\u0000` remain literal text.
Response conversion preserves captured text without applying creation validation.

Unrecognized handling source-resource kinds are returned as `Unknown`. The
handling response schema accepts that fallback; source-type query filters still
accept only `Rack` and `Component`.

The Site Agent's Flow proxy encodes response enums numerically so REST can
retain unrecognized entries in condition lists across version differences.
Public REST responses use enum names, with `Unknown` for unrecognized values.

External Rack selectors must be nonempty, use valid UTF-8, and contain no NUL
bytes. REST returns HTTP 400 for encoded NUL or invalid UTF-8 in Rack binding
paths, exact-name filters, and Rack/source query filters before dispatch. Flow
and inventory lookups reject invalid external IDs before querying storage, so
an invalid ID cannot select a different Rack after SQL formatting. Valid
multibyte characters and literal percent sequences remain unchanged after the
single URL decode.

A Site that lacks support for policy enabled-state changes, binding assignments,
binding listing, or handling listing returns HTTP 501. Upgrade Site services
before retrying. Unsupported operations do not change policies or bindings.

### Upgrading to unique policy names

Before applying migration `20261201000000_unique_event_rule_names`, pause policy
creation across all Flow writers and check for duplicate persisted names:

```sql
SELECT name, count(*)
FROM event_rules
GROUP BY name
HAVING count(*) > 1;
```

Resolve each collision with operator-approved renaming, keeping names within the
shared validation limits. Preserve policy UUIDs, enabled states, bindings, and
handling history; the migration does not merge, rename, or delete policies.
The constraint fails visibly if duplicate names remain. With creation still
paused, apply the migration and deploy writers that map occupied names to
conflicts before resuming creation. Older writers encounter a database uniqueness
error when attempting a duplicate name; they do not implement the new conflict
response. The rollback removes the constraint and permits duplicate names again.

The forward migration `20261201010000_event_rule_binding_revision` adds a shared
`bigint NO CYCLE` sequence and a required positive revision column. Existing
bindings receive distinct revisions without changing policy IDs, scope, UUIDs,
or timestamps. Inserts use the database default; replacements set the revision
with `nextval(...)` in the mutation transaction and return that saved value.
Keep the sequence when deleting individual bindings. Deploy the migrated Flow
and Site Agent before REST clients use revision preconditions.

## Binding and selection contract

A binding assigns a persisted rule to one scope:

- `SITE` must omit its ID.
- `RACK` requires the UUID of an existing Flow inventory rack.

The binding event type is derived from the rule; clients cannot provide a
different type. For each event type, only one rule can occupy the site scope
and only one rule can occupy each rack scope. A rule may be bound to several
racks. `PutEventRuleBinding` also permits sharing the same rule across Site
and Rack scopes; `CreateEventRuleBinding` retains its original mixed-scope
restriction for callers using that operation.

Binding APIs use `(event_type, scope)` for get and delete. The binding UUID is
returned as data but is not the deletion key. `PutEventRuleBinding` atomically
assigns or replaces an existing policy for a scope. `ListEventRuleBindings`
returns its explicit references. `DeleteEventRuleIfUnbound` rejects bound policies
atomically with binding writes, even when the policy is disabled. Remove or
replace every binding before deleting its policy.

When Flow removes or purges a Rack, it removes all of that Rack's bindings in
the same database transaction, including removals through expected-inventory
synchronization. Site bindings, other Racks' bindings, and shared policy
definitions are preserved. Reintroducing the Rack does not restore its removed
bindings.

Flow selects the first enabled rule in this order:

1. rack binding;
2. site binding; and
3. built-in fallback.

A binding to a disabled rule remains stored but is skipped. Consequently,
`GetEventRuleBinding` can return a custom rule while
`GetEffectiveEventRule` returns the site rule or built-in fallback. Enabling
the custom rule makes that existing binding effective.

`GetEffectiveEventRule` requires an existing rack UUID or component UUID. A
component is resolved to its owning rack before rule selection.

## Leakage runtime configuration

The leakage job requires a registered NICo provider. Without one, Flow does not
create the job.

| Setting | Default | Contract |
|---|---|---|
| `disable_leak_detection` | `false` | `true` disables the leakage job entirely. |
| `leak_detection_interval` | `1m` | Positive Go duration between scheduled collections. |

When leakage detection is not disabled,
`FLOW_EVENT_RULE_LEAK_DETECTION_ENABLED` selects the implementation at service
startup:

- unset or a false value selects the legacy direct leakage handler;
- a true value selects event-rule ingestion; and
- an invalid value fails leakage-job setup.

Accepted true values are `1`, `t`, `T`, `TRUE`, `true`, and `True`. Accepted
false values are `0`, `f`, `F`, `FALSE`, `false`, and `False`. Changing the
value requires a Flow restart.

```bash
export FLOW_EVENT_RULE_LEAK_DETECTION_ENABLED=true
./flow serve --dev-mode
```

### Helm deployment

The `nico-flow` chart maps `flowConfig.disableLeakDetection` and
`flowConfig.leakDetectionInterval` to the corresponding settings in
`/etc/flow/flowconfig.yaml`. Their chart defaults are `false` and `1m`,
respectively. Use `extraEnv.flow` to set the implementation selector on the
Flow container:

```yaml
flowConfig:
  disableLeakDetection: false
  leakDetectionInterval: 1m

extraEnv:
  flow:
    - name: FLOW_EVENT_RULE_LEAK_DETECTION_ENABLED
      value: "true"
```

`flowConfig.disableLeakDetection: true` prevents the leakage job from being
created, regardless of the environment variable. When leak detection is not
disabled, `FLOW_EVENT_RULE_LEAK_DETECTION_ENABLED` selects the legacy or
event-rule implementation, and `flowConfig.leakDetectionInterval` controls how
often that implementation runs. A Helm upgrade that changes these values rolls
the Flow pod so the file and environment changes take effect.

See the [`nico-flow` chart documentation](../../../helm/nico-flow/README.md)
for the complete chart configuration contract.

## gRPC API

| Method | Contract |
|---|---|
| `CreateEventRuleWithState` | Atomically creates a persisted rule with its initial `enabled` state; omission defaults to disabled. |
| `CreateEventRule` | Deprecated v1 creation method; omitted `enabled` defaults to disabled. Older servers ignore `enabled`. |
| `GetEventRule` | Gets a persisted or built-in rule by UUID. |
| `GetEffectiveEventRule` | Resolves the effective rule for an existing rack or component. |
| `ListEventRules` | Preserves the v1 event-type, enabled-state, and pagination selectors for persisted and built-in rules. |
| `QueryEventRules` | Adds exact-name and explicit-binding filters, combined with the other filters before pagination. REST uses this RPC without fallback; older servers return `Unimplemented`. |
| `UpdateEventRule` | Deprecated v1 replacement of metadata or the complete action list, including bound policies; preserves UUID, event type, enabled state, and bindings. |
| `SetEventRuleEnabled` | Sets persisted-rule participation in selection; requires an explicit `enabled` value. |
| `EnableEventRule` | Deprecated v1 adapter for `SetEventRuleEnabled` with `enabled: true`. |
| `DisableEventRule` | Deprecated v1 adapter for `SetEventRuleEnabled` with `enabled: false`. |
| `DeleteEventRule` | Existing v1 deletion method. This implementation rejects bound policies; older Flow versions cascade deletion to bindings. Use `DeleteEventRuleIfUnbound` to require protection. |
| `DeleteEventRuleIfUnbound` | Requires atomic unbound-only deletion; rejects remaining bindings even for disabled policies. Older servers return `Unimplemented`; REST uses this RPC without fallback. |
| `CreateEventRuleBinding` | Occupies one site or rack selection scope. |
| `PutEventRuleBinding` | Atomically creates or replaces a Site or Rack assignment to an existing policy, preserving its definition and enabled state. |
| `GetEventRuleBinding` | Gets the binding at an event-type and scope pair. |
| `ListEventRuleBindings` | Filters and paginates explicit assignments, including bindings to disabled policies. |
| `DeleteEventRuleBinding` | Legacy scope deletion; optional expected policy and revision preconditions are checked when supplied. |
| `DeleteEventRuleBindingIfRevision` | Requires a positive `expected_revision`; atomically rejects a changed revision with `AlreadyExists`. REST DELETE uses this RPC. |
| `ListEventHandlings` | Filters and paginates handling results using captured event, policy, Rack, and exact-source associations. |
| `ListTasks` | Lists Tasks by target Rack and optional captured event provenance; includes terminal Tasks unless `active_only` is true. |

Use `CreateEventRuleWithState` with `CreateEventRuleWithStateRequest` for new
integrations. Its plain Boolean `enabled` defaults to `false` when omitted.
Older Flow servers return `Unimplemented` without creating a policy. Do not
fall back to `CreateEventRule`: older implementations ignore the initial state
and create a disabled policy. The deprecated creation RPC
remains supported throughout v1; removal is reserved for a future v2 API.

REST policy listing uses `QueryEventRules`, including when no optional filter is
supplied. It shares the rule manager and store with `ListEventRules`. A Site
without query support returns HTTP 501; upgrade Site services before retrying.
REST does not fall back to the legacy list method, because it cannot enforce
`name` or `bound`. The legacy `ListEventRulesRequest` retains only `event_type`,
`enabled`, and `pagination`. Both RPCs return `ListEventRulesResponse`, with the
matching total and the requested page of persisted policies followed by built-ins.

REST policy creation uses `CreateEventRuleWithState`, defaulting omitted
`enabled` to `true`. A Site without support returns HTTP 501 without creating
a policy. Upgrade Flow before retrying. REST does not reconcile the state with
a separate enable or disable call after creation.

`v1.Flow/EnableEventRule` and `v1.Flow/DisableEventRule` remain supported
throughout v1. Both accept their original request containing only `ruleId` and
return the `EventRule` produced by `SetEventRuleEnabled`, including its validation
and error behavior. Migrate callers to `v1.Flow/SetEventRuleEnabled` by adding
`enabled: true` for enable calls or `enabled: false` for disable calls. Removal
of the deprecated methods is reserved for a future v2 API.

The examples use gRPC reflection, which requires `--dev-mode`, and assume Flow
is listening without TLS on `localhost:50051`. Replace the example UUIDs with
IDs from your environment.

### Inspect the built-in fallback

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "rackId": {"id": "11111111-1111-4111-8111-111111111111"}
}' localhost:50051 v1.Flow/GetEffectiveEventRule
```

With no enabled persisted override, the response is the built-in leakage rule
and has `readOnly: true`.

List rules with optional event-type and enabled filters:

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "pagination": {"offset": 0, "limit": 25}
}' localhost:50051 v1.Flow/ListEventRules
```

Filters apply before pagination. Results contain persisted rules first and
built-in rules second; each group is ordered by ascending rule UUID. If
pagination is omitted, offset defaults to 0 and limit defaults to 100. The
response `total` is the matching count before pagination.

### Create a disabled custom rule

This no-op example exercises selection without a hardware side effect:

```bash
grpcurl -plaintext -d '{
  "name": "Leakage audit only",
  "description": "Exercise event selection without a hardware side effect.",
  "eventType": "hardware.leak.detected",
  "actions": [
    {
      "name": "record_critical_leak",
      "condition": {
        "severities": ["EVENT_RULE_SEVERITY_CRITICAL"]
      },
      "noop": {
        "reason": "End-to-end event-rule validation"
      }
    }
  ]
}' localhost:50051 v1.Flow/CreateEventRule
```

Save the returned rule UUID. The response has `enabled: false` and
`readOnly: false`.

A task-submission action uses this shape:

```json
{
  "name": "power_off_affected_components",
  "condition": {
    "severities": ["EVENT_RULE_SEVERITY_CRITICAL"]
  },
  "submitTask": {
    "targetStrategy": "EVENT_RULE_TARGET_STRATEGY_AFFECTED_COMPONENTS",
    "conflictStrategy": "EVENT_RULE_CONFLICT_STRATEGY_QUEUE",
    "description": "Leakage response",
    "operation": {
      "powerControl": {
        "operation": "POWER_CONTROL_OPERATION_FORCE_POWER_OFF"
      }
    }
  }
}
```

### Bind the rule

All binding RPCs use `EventRuleScope`. A Site scope omits both identifiers. A
Rack scope supplies exactly one of `id` (the canonical Flow UUID) or
`rackExternalId` (the external inventory ID). Empty external IDs, both identifiers,
or either identifier on a Site scope return `InvalidArgument`. UUID-shaped
external IDs remain external IDs. Flow resolves them before invoking the manager;
returned scopes contain the canonical `id` and omit `rackExternalId`.
Existing requests using only `scope.type` and `scope.id` remain supported.

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "scope": {
    "type": "EVENT_RULE_SCOPE_TYPE_RACK",
    "id": {"id": "11111111-1111-4111-8111-111111111111"}
  }
}' localhost:50051 v1.Flow/CreateEventRuleBinding
```

For a site binding, omit the ID:

```json
{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "scope": {"type": "EVENT_RULE_SCOPE_TYPE_SITE"}
}
```

Creating a rack binding with an unknown rack UUID returns `InvalidArgument`.
To select a Rack by external ID instead, replace `scope` in the request with:

```json
{
  "type": "EVENT_RULE_SCOPE_TYPE_RACK",
  "rackExternalId": "rack-17"
}
```

### Enable and verify the rule

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "enabled": true
}' localhost:50051 v1.Flow/SetEventRuleEnabled
```

Call `GetEffectiveEventRule` again with the bound rack or one of its component
IDs. Verify that the returned rule UUID is the custom rule UUID before enabling
a producer that can cause hardware side effects.

### Replace, disable, unbind, or delete

New integrations should create a replacement rule and replace the affected
bindings with `PutEventRuleBinding` when changing a definition. Delete the old
rule once it has no remaining bindings. REST permits only enabled-state changes
on an existing policy.

The deprecated v1 `UpdateEventRule` RPC retains in-place replacement of metadata
or the complete action list, including for a bound policy. Its original request
uses `ruleId` and exactly one of `metadata` (`name` and `description`) or `actions`
(an object containing the complete `actions` list). Metadata replacement requires
a valid unique name; omitted or empty description clears it. Action replacement
requires a nonempty validated list. The RPC preserves the policy UUID, event type,
enabled state, and bindings. Built-ins remain read-only. It remains supported
throughout v1; removal is reserved for a future v2 API.

Legacy metadata updates can rename policies and release the original name for
reuse. An original-name lookup alone therefore cannot establish the outcome of
a timed-out creation if legacy clients can rename policies. Existing events
retain their captured policy and execution-plan snapshots after either kind
of legacy edit; later events use the updated policy.

To disable a rule without removing its bindings or canceling existing Tasks:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "enabled": false
}' localhost:50051 v1.Flow/SetEventRuleEnabled
```

`DeleteEventRuleBinding` accepts the v1 request containing only `eventType` and
`scope`: omitting `expectedRuleId` deletes the binding occupying that resolution
slot without a policy precondition. The lookup and deletion are atomic with
binding replacement.

To protect against deleting a replacement binding, include `expectedRuleId` as
shown below. It must contain a valid non-zero UUID. After request and scope
validation succeeds, a different policy on an existing binding returns
`AlreadyExists` without deletion; an empty or malformed UUID returns
`InvalidArgument`. An absent binding returns `NotFound` with or without the
precondition. The REST binding-delete endpoints require the policy ID and always
use the conditional mode. External Rack resolution precedes the binding check,
so a lookup failure can be returned before a binding mismatch or absence is checked.

Delete a rack binding by its resolution slot and expected policy:

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "expectedRuleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "scope": {
    "type": "EVENT_RULE_SCOPE_TYPE_RACK",
    "id": {"id": "11111111-1111-4111-8111-111111111111"}
  }
}' localhost:50051 v1.Flow/DeleteEventRuleBinding
```

A rule can be deleted only after all of its bindings have been removed or
replaced. Deletion does not rewrite or remove events and executions that already
snapshot that rule.

## Errors and concurrent mutations

| Code | Meaning |
|---|---|
| `InvalidArgument` | Malformed input, unsupported event type or action capability, invalid rule, or invalid rack scope. |
| `NotFound` | Rule, binding, or effective-rule target does not exist. |
| `AlreadyExists` | Policy name is occupied, binding revision is stale, or a binding no longer references the expected policy. |
| `FailedPrecondition` | Built-in mutation, binding conflict, policy deletion with remaining bindings, an unsupported stored format version, or an unconfigured event-rule manager. |
| `Internal` | Unclassified storage or dependency failure. |

Enabled-state changes use last-write-wins semantics without an etag or revision
precondition. Enabling validates the loaded definition before the desired
state is applied atomically. Repeating the current state preserves `updated_at`.
Omitting `enabled` returns `InvalidArgument`; explicit `false` disables the rule.
Concurrent legacy definition edits are independently validated; the enabled
row can differ from the snapshot validated by the enable request.
Each binding replacement is atomic for its event-type and scope slot. Clients
that require serialized administration must coordinate it outside this API.
