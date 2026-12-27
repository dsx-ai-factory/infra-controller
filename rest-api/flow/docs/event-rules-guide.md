# Event Rules Usage Guide

This guide explains how to configure and operate Flow event rules through its
gRPC API. For processing, persistence, deduplication, and claim-recovery
details, see [Event-Rule Architecture](event-rule-architecture.md). For exact
protobuf definitions, see the [gRPC API reference](grpc-api.md). Review the
[intentional compatibility changes](#intentional-compatibility-changes) and
[caller migration summary](#caller-migration-summary) before upgrading callers
or Flow. Before introducing action-v2 writers, meet the
[action-v2 rollout prerequisite](#action-v2-rollout-prerequisite), even for
ordinary writes without new fields.

## Supported event type

| Event type | Producer | Built-in response |
|---|---|---|
| `hardware.leak.detected` | NICo leakage polling for racks, compute components, and NVSwitch components | Force-power-off affected components |

Flow rejects a syntactically valid but unregistered event type with
`InvalidArgument`. The v1 API does not provide a method to list supported event
types.

## Recommended workflow

1. Inspect the built-in rule for an inventory target.
2. Create a disabled persisted rule with `enabled: false` to stage the change.
   Omitting `enabled` also creates a disabled rule. Creation validates the rule
   and stores its initial state atomically.
3. Bind the rule to an existing rack or to the site.
4. Enable the rule.
5. Resolve the effective rule for the intended rack or component and verify
   its UUID.
6. Exercise the event producer only after that verification.

Keep a policy disabled while preparing its bindings. Disabled policies do not
participate in selection; enabling a bound policy makes it eligible immediately.

## Rule contract

A rule contains a UUID, name, description, enabled state, event type, and one
or more uniquely named actions.

Policy creation and exact-name filters require nonempty names containing valid
UTF-8 without NUL bytes or leading/trailing Unicode whitespace, limited to
128 UTF-8 bytes. Names may contain spaces and are matched case-sensitively without
normalization. Persisted policy names are unique within the Site, across event
types and enabled states; built-in names are outside this uniqueness constraint.
Action names are required lower-snake-case identifiers such as
`power_off_affected_components`.

The response field `read_only` identifies built-in rules:

- built-in rules have `read_only = true`, are always enabled, and cannot be
  mutated or bound; and
- persisted rules have `read_only = false` and default to disabled when
  `enabled` is omitted on creation.

Attempts to update, enable, disable, delete, or bind a built-in rule return
`FailedPrecondition`.

### Conditions

Each action can restrict matching by source resource kind, event severity, and
resolved component type:

- values within each list (`resource_kinds`, `severities`, or `component_types`)
  use OR semantics;
- different fields combine with AND semantics; and
- an omitted or empty protobuf list imposes no constraint.

`resource_kinds` accepts `EVENT_RESOURCE_TYPE_RACK` and
`EVENT_RESOURCE_TYPE_COMPONENT`. It describes the
source, independently of the action's target strategy. Use a Rack-only condition
for Rack leakage and a Component condition for component leakage. Component-type
conditions match only component sources; a Rack-only condition combined with
component types is rejected.

Conditions filter the selected policy's actions. If none matches, Flow records
the event without creating an action execution; it does not fall back to another
policy.

Resource-kind conditions are accepted by `CreateEventRule`. `UpdateEventRule`
changes only the description and preserves all existing action conditions;
action replacements are rejected. Older Flow servers can ignore resource-kind
conditions on creation. See the
[creation deployment requirement](#deployment-order-for-policy-creation).

#### Stored format compatibility

New action writes use action schema version 2. Policy envelopes and execution
plans retain version 1. The decoder reads action versions 1 and 2; a v1 action
has no resource-kind restriction. No database migration or rewrite is needed for
existing rows. New writes, including captured policy snapshots and writes without
a resource-kind condition, use action v2. Readers limited to action v1 cannot
read these new policies or snapshots during a mixed-version rollout, despite
the version 1 outer envelopes. Follow the
[action-v2 rollout prerequisite](#action-v2-rollout-prerequisite) before starting
any upgraded writer.

An unsupported stored action, policy, or execution-plan version produces a typed
unsupported-version error. The error survives persistence-layer wrapping and is
returned as gRPC `FailedPrecondition`, with the format and version and guidance
to use a compatible Flow version. Malformed data in a supported format returns
`Internal`. Earlier Flow binaries may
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

Before relying on this override, follow the
[creation deployment requirement](#deployment-order-for-policy-creation).
Older Flow servers can silently ignore `TaskOperation.rule_id` and use normal
rule resolution. Requests that omit the override keep normal rule resolution.

The [Flow protobuf definition](../proto/v1/flow.proto) documents `TaskOperation`,
its optional `rule_id`, and the `PowerControl` and `FirmwareControl` payloads.

Task conflict strategies are:

- `QUEUE`: queue the task behind conflicting work.
- `REJECT`: reject conflicting work. Task-submission errors are retryable under
  the event-rule execution policy.

For `hardware.leak.detected`, a `ForcePowerOff` power control operation with
`overrideReadinessCheck: true` uses preempting admission instead of either
configured queue or reject strategy. It can interrupt conflicting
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
| `COMPONENT` | The component that produced the event. A Rack source fails target resolution. Supported for both existing and new policies. |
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

`COMPONENT` and `SOURCE` are distinct supported strategies for both existing
and new policies. `COMPONENT` retains protobuf value 1 and the persisted
`component` token. `SOURCE` uses protobuf value 4 and the persisted `source`
token. `RACK` retains value 2, and `AFFECTED_COMPONENTS` retains value 3.
Binary protobuf and ProtoJSON preserve these distinctions; `COMPONENT` is not
an alias for `SOURCE`.

A stored v1 `component` action retains its original component-only resolver.
The decoder does not add a resource-kind condition or reinterpret the strategy
as `SOURCE`. If its conditions match a Rack trigger, target resolution returns
a terminal planning error before the event or any action execution is committed.
Other actions in the same plan are not committed either. Component triggers
continue targeting the reporting component. No policy UUID, binding, or stored
execution plan is rewritten to adopt the new strategy.

Use `SOURCE` with a Component resource-kind condition when Rack triggers should
exclude the action during condition matching instead of causing a planning
error. If no actions match, Flow records the event with no executions; this is
a different contract from a Component target-resolution failure. To change an
existing policy's strategy, create a replacement policy and replace its bindings.

New snapshots use action v2 and preserve the strategy token: Component remains
`component`, and Source remains `source`. A v2 `component` action also uses the
Component resolver. Before upgrading a deployment that used a pre-release v2
format, verify the intended meaning of its policy and snapshot tokens; a
`component` token is never automatically broadened to Source. Do not bulk-rewrite
v1 component tokens to adopt Source.

Upgrade every serving Flow instance before creating policies using `SOURCE`.
Older Flow servers do not support value 4, and older ProtoJSON descriptors reject
`EVENT_RULE_TARGET_STRATEGY_SOURCE`; substituting `COMPONENT` changes the target
behavior. Component requests and stored v1 Component policies retain their original
meaning. Source support does not make action v2 readable by older binaries;
see [Stored format compatibility](#stored-format-compatibility) for reader and
rollback requirements. The built-in affected-components policy is unchanged.

### Handling records and Task queries

`ListEventHandlings` returns retained policy decisions and their aggregate results.
Each record includes a stable handling `id`, source type and public identifier,
event type and summary, captured policy UUID and matched actions, aggregate
status, reason and message, and Tasks with their IDs and statuses. The handling ID
is preserved across retries and status updates. Individual execution attempts,
observation counts, and the original raw source payload are not exposed.

`event_first_observed_at` is the first accepted source observation time. It can
precede `handled_at` and is not necessarily the condition's start time. Duplicate
observations preserve it; older records or sources without that timestamp omit it.
`resource_id` is the public identifier read from inventory when the response is
built. It can change after an inventory rename. An empty value means the public
identifier is unavailable and cannot be used as a source filter.

Flow computes the handling result. An empty `tasks` list can represent failure,
retry, a skipped action, or no action. Large snapshots can exceed the client's
receive limit; see the [large-response workaround](#large-handling-responses).
See [Query handling results](#query-handling-results) for source, policy, and
captured Rack filtering and their live-inventory requirements.

`ListTasks` accepts an `event_filter` to select Tasks by captured event type or
policy UUID. A present empty event filter selects all event-triggered Tasks.
Target selectors combine with the event filter using AND. Verify the returned
`applied_filters` before relying on those selectors when server versions can
differ. See [Query Tasks created by event rules](#query-tasks-created-by-event-rules)
for gRPC examples.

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

The gRPC response carries aggregate status, reason, and a curated message.
Internal `Unknown` aggregate results use the unspecified protobuf status.
Each Task has its own status; Tasks within a handling order by creation time and
Task UUID ascending. Human-readable messages never include raw backend diagnostics.

### Action-v2 rollout prerequisite

The transition from v1-only action readers requires a maintenance rollout for
each shared Site database. No v1-only reader may remain active when an upgraded
writer starts. This requirement applies even when callers use no new fields:
ordinary policy creation and background event processing can write action v2,
including captured snapshots of built-in policies.

Blocking new-feature requests, disabling selected policies, or upgrading callers
alone does not prevent these writes. Do not use a mixed-version rolling update
for this transition. Follow the [maintenance procedure](#upgrading-to-unique-policy-names)
to stop the old instances and background workers, prevent their automatic restart,
replace every v1-only deployment, and then start only action-v2-capable instances.

After action-v2 records exist, every reader must remain compatible with that
format. Rolling the schema back does not convert policies or captured snapshots
back to action v1 and does not make a v1-only binary safe to restart.

### Upgrading to unique policy names

Migration `20261214224802_enhance_event_rules` installs unique policy names,
binding revisions, and captured event observation time and Rack context in one
upgrade. It requires a Flow maintenance window. Flow has no API to pause policy
writes. Disabling policies does not prevent creation or renaming. Use this
procedure for each Site database:

1. Stop every Flow instance and any other process that decodes policies or
   captured snapshots from this Site database. Prevent automatic restarts and
   keep service traffic stopped. Wait for the instances and background workers
   to exit and confirm that their database transactions have ended before
   checking names. This prevents policy creation and legacy `UpdateEventRule`
   renames from introducing duplicates, and prevents v2 writes while v1-only
   readers remain active.
2. Check for duplicate persisted names:

   ```sql
   SELECT name, count(*)
   FROM event_rules
   GROUP BY name
   HAVING count(*) > 1;
   ```

   List the affected policies by UUID to decide which names to change:

   ```sql
   SELECT id, name, event_type, enabled
   FROM event_rules
   WHERE name IN (
       SELECT name
       FROM event_rules
       GROUP BY name
       HAVING count(*) > 1
   )
   ORDER BY name, id;
   ```

3. With Flow writers still stopped, resolve collisions through operator-approved
   SQL renames that meet the name validation rules above. Preserve policy UUIDs,
   enabled states, bindings, and handling history. Allow no other creation or
   rename writes. For each selected policy, replace the example UUID below with
   its UUID from the lookup and choose an approved name not used by another policy:

   ```sql
   UPDATE event_rules
   SET name = 'Policy - Rack response'
   WHERE id = '22222222-2222-4222-8222-222222222222'::uuid
   RETURNING id, name;
   ```

   Require exactly one returned row with the intended UUID and name. Do not
   rename by the duplicate name, which could change multiple policies. The update
   changes only the selected policy's name; its UUID and bindings remain intact.
   Repeat the duplicate-name check from step 2 and require an empty result.
   Keep Flow writers stopped and allow no further creation or rename writes from
   this final check until the uniqueness constraint is installed.
4. Run `flow db migrate` using the upgraded binary and the Site's database
   configuration. The migration does not merge, rename, or delete policies. It
   fails with SQLSTATE `23505` if duplicate names remain; resolve them and rerun
   the migration before restarting Flow. Do not resume writes if the migration
   fails for another reason; resolve that failure first.
5. Confirm that the uniqueness constraint is installed. While services remain
   stopped, replace every v1-only Flow deployment and any other policy or snapshot
   decoder with a version that reads action v1 and v2. Verify that no old process
   remains and that restart controllers will use only compatible versions before
   starting any upgraded writer. Start only upgraded Flow instances, then restore
   automatic restarts and client traffic. Upgraded writers map occupied names to
   conflicts and reject policy renames and action replacements; only descriptions
   and enabled states can change in place.

Do not start a v1-only reader or an older writer during this procedure. After the constraint is
installed, older writers encounter a database uniqueness error for a duplicate
name; they do not implement the new conflict response. The rollback removes the
constraint and permits duplicate names again. It also drops the captured event
observation-time and Rack-context columns and their Rack-history index, and
removes the binding revision column. Values in those columns are lost on rollback,
but the revision sequence and its counter are deliberately retained. Stop upgraded
services and dependent callers before rolling the schema back. Schema rollback does not convert action-v2 data; the
[stored-format requirements](#stored-format-compatibility) still apply.

The same migration adds a shared
`bigint NO CYCLE` sequence and a required positive revision column. Existing
bindings receive distinct revisions without changing policy IDs, scope, UUIDs,
or timestamps. Inserts use the database default; replacements set the revision
with `nextval(...)` in the mutation transaction and return that saved value.
Keep the sequence when deleting bindings and across schema rollback. Down detaches
its column ownership before dropping `revision`; re-upgrade reuses that allocator
and assigns fresh revisions above all previously issued values, including values
consumed by rolled-back transactions. A policy assignment may have changed while
older services were running, so revisions read before rollback must no longer
authorize replacement or deletion. Revisions read after re-upgrade authorize
matching requests normally.

Do not drop, restart, or reseed the sequence from remaining binding rows: deleted
bindings and aborted transactions may already have consumed higher values. After
re-upgrade, read the current binding and confirm the intended policy before issuing
a new mutation; do not refresh a stale request's revision automatically. Deploy
the migrated Flow before callers rely on revision preconditions.

The added `events.first_observed_at` and `events.rack_id` columns are nullable.
Existing events retain NULL in both columns because their original observation
time and Rack membership cannot be reconstructed. New observations can populate
these fields; Rack-context filtering excludes records without captured context.

## Binding and selection contract

A binding assigns a persisted rule to one scope:

- `SITE` must omit its ID.
- `RACK` requires exactly one of a canonical Rack UUID (`scope.id`) or an external
  inventory ID (`scope.rack_external_id`), resolving to an existing Rack.

Creation derives the binding event type from the policy. Its optional `event_type`
verifies the intended slot: when supplied, it must be nonempty, valid, and match
the policy. Omission remains supported. Replacement requires an event type
matching the destination policy. For each event type, only one policy
can occupy the Site scope and only one can occupy each Rack scope. A policy may
be shared across Site and Rack scopes.

This deliberately removes the earlier restriction that one policy could not mix
Site and Rack bindings. Creating a binding in another empty scope now succeeds
instead of returning a mixed-scope conflict. Each event-type/scope pair still
has at most one binding, and selection still considers enabled Rack policies
before enabled Site policies.

`CreateEventRuleBinding` requires an empty slot and returns `AlreadyExists`
for an occupied slot, even when it already references the requested policy.
A missing destination policy returns `InvalidArgument`; neither failure writes a
binding.
`ReplaceEventRuleBinding` requires a positive `expected_revision` from the
assignment being replaced. Missing, zero, or negative revisions return
`InvalidArgument` before mutation. After request, scope, and destination-policy
validation succeeds, a changed revision or absent binding returns `AlreadyExists`.
A missing destination policy or event-type mismatch returns `InvalidArgument`
before that binding precondition is checked. Assigning the same policy with its
matching revision is a no-op and preserves the revision. Both RPCs return the
binding directly and preserve the policy's definition and enabled state.

Binding APIs use `(event_type, scope)` for get and delete. The binding UUID is
returned as data but is not the deletion key. `ListEventRuleBindings` returns
explicit references. `DeleteEventRule` rejects bound policies atomically with
binding writes, even when the policy is disabled. Remove or replace every binding
before deleting its policy.

When upgraded Flow removes or purges a Rack, it removes all of that Rack's
bindings in the same database transaction, including removals through expected-inventory
synchronization. Site bindings, other Racks' bindings, and shared policy
definitions are preserved. Reintroducing the Rack does not restore its removed
bindings. Bindings left by Rack retirement before the upgrade require
[manual cleanup](#manual-cleanup-of-bindings-to-previously-retired-racks).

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

### Binding revisions and retries

Every explicit binding has a positive signed-64-bit `revision` allocated by one
PostgreSQL sequence shared by all bindings in the Site. ProtoJSON represents it
as a decimal string. Replacement and deletion/recreation allocate fresh revisions;
a same-policy assignment with the matching revision and a policy enabled-state
change preserve the revision. Unrelated bindings retain their stored revisions.
Sequence gaps are expected, and allocation order is not transaction commit order.

The binding UUID can remain unchanged during replacement. Use the revision from
the original read to detect A-to-B-to-A replacement and deletion/recreation.
`ReplaceEventRuleBinding` requires that revision. `DeleteEventRuleBinding` also
requires it and can additionally check the policy UUID with `expected_rule_id`.
Both compare their preconditions atomically with the mutation.

After a timeout, a read is a snapshot and does not establish whether a pending
mutation has finished. Retain the original preconditions when retrying. Do not
substitute a newly read revision automatically, because that authorizes a different
change. A same-policy replacement can succeed repeatedly without changing state
while its revision still matches and the destination policy and scope remain
valid. Enabled-state updates have no revision precondition and a delayed request
can overwrite a later state change.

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

When an image change introduces action-v2 writers, follow the
[maintenance rollout](#action-v2-rollout-prerequisite) before starting the new
pods so that no v1-only reader remains active during the transition.

See the [`nico-flow` chart documentation](../../../helm/nico-flow/README.md)
for the complete chart configuration contract.

## gRPC API

| Method | Contract |
|---|---|
| `CreateEventRule` | Atomically creates a persisted rule with its requested initial `enabled` state and resource-kind conditions; omitted state defaults to disabled. Upgrade all serving Flow instances before callers rely on these fields; older servers can silently ignore them. |
| `GetEventRule` | Gets a persisted or built-in rule by UUID. |
| `GetEffectiveEventRule` | Resolves the effective rule for a registered event type and exactly one existing canonical Rack or component UUID. It can return an inherited or built-in rule. |
| `ListEventRules` | Lists persisted and built-in policies with optional event-type, enabled-state, exact-name, and explicit-binding filters before pagination. Upgrade all serving Flow instances before callers rely on name or bound filters; older servers can silently ignore them. |
| `UpdateEventRule` | Updates only the description, including for a bound policy; preserves UUID, name, event type, enabled state, actions, and bindings. Renames and action replacements return `InvalidArgument`. |
| `EnableEventRule` | Enables selection after runtime validation; returns the written policy snapshot. |
| `DisableEventRule` | Disables selection without removing bindings or canceling existing Tasks; returns the written policy snapshot. |
| `DeleteEventRule` | Atomically deletes an unbound persisted policy. Remaining bindings return `AlreadyExists` without mutation, including for disabled policies. Upgrade every serving Flow instance before deploying callers that require this guarantee; older servers cascade-delete bindings. |
| `CreateEventRuleBinding` | Creates an assignment in an empty Site or Rack slot, optionally verifying `event_type`. An occupied slot returns `AlreadyExists`; a missing destination policy returns `InvalidArgument`. |
| `ReplaceEventRuleBinding` | Replaces an existing Site or Rack assignment only with its positive, matching revision. It cannot create a binding; a matching same-policy assignment is a no-op. |
| `GetEventRuleBinding` | Gets the explicit assignment at an event-type and scope pair, including a disabled policy's binding. Returns its revision; an empty slot returns `NotFound`, without inheritance. |
| `ListEventRuleBindings` | Lists explicit assignments with optional policy, event-type, scope-type, and external Rack filters combined with AND before pagination; disabled policies' assignments remain visible. |
| `DeleteEventRuleBinding` | Requires the caller's positive `expected_revision`; atomically rejects a changed revision or optional policy mismatch with `AlreadyExists`. An absent binding returns `NotFound`. Upgrade every serving Flow instance before relying on these checks; older servers can ignore them. |
| `ListEventHandlings` | Lists handling results and immutable matched-action snapshots, with an authoritative aggregate status and 64-bit `total_count`. Supports event type, captured policy, captured Rack context, and exact-source filters. |
| `ListTasks` | Lists Tasks by target Rack and optional captured event provenance; includes terminal Tasks unless `active_only` is true. |

All methods above use the `v1.Flow` service. Policy and binding UUID selectors
must be nonzero. Effective-rule lookups use canonical inventory UUIDs. Binding
scopes accept canonical Rack UUIDs or external Rack IDs; collection Rack filters
use external IDs, including UUID-shaped external IDs.

### Intentional compatibility changes

Apply the [action-v2 rollout prerequisite](#action-v2-rollout-prerequisite) to
every deployment and rollback below. The per-method requirements additionally
control when callers can rely on new fields and preconditions.

The changes below deliberately replace parts of the earlier v1 contract. The
service name remains `v1.Flow`; this update does not retain the replaced behavior
through legacy request forms or alternate RPC names. Existing callers must adapt
where noted. Additive fields can be ignored by older servers, so upgrade every
serving Flow instance before deploying callers that depend on their semantics.
Do not route those callers to older instances, and stop or roll them back before
rolling Flow back.

1. **Persisted policy names are unique.** Names are unique across event types and
   enabled states in one Site. Valid creation requests using an occupied name
   return `AlreadyExists`, including identical retries. Resolve existing duplicate
   names during the [unique-name migration](#upgrading-to-unique-policy-names);
   the migration does not merge or rename policies automatically.
2. **Policy definitions are immutable.** `UpdateEventRule` changes only the
   description. Renames and action replacements that the earlier v1 RPC accepted
   now return `InvalidArgument`. Create a new uniquely named policy and replace
   its bindings for those changes. Description updates and the supported
   Enable/Disable RPCs preserve the existing policy UUID and bindings.
3. **Policy deletion no longer cascades.** `DeleteEventRule` returns
   `AlreadyExists` while any binding remains, including for a disabled policy.
   Remove or replace every binding first. A successful deletion preserves captured
   handling records and policy snapshots. Older servers still cascade, making
   the [Flow-first deployment order](#deployment-order-for-policy-deletion)
   mandatory for callers relying on unbound-only deletion. Bindings left by
   earlier Rack retirement require
   [manual cleanup](#manual-cleanup-of-bindings-to-previously-retired-racks).
4. **Binding creation uses the revised error codes.** `CreateEventRuleBinding`
   reports a missing destination policy as `InvalidArgument` instead of
   `NotFound`, and an occupied scope as `AlreadyExists` instead of
   `FailedPrecondition`. Other errors keep their own classification. Its optional
   `event_type` verifies the policy before writing; omission preserves
   policy-derived event-type selection. Update callers that inspect the old codes.
5. **Binding writes have distinct preconditions.** Create requires an empty slot;
   Replace requires an existing assignment and its positive observed revision.
   `DeleteEventRuleBinding` also requires the positive observed revision, with an
   optional additional policy UUID check. Earlier deletion requests containing
   only event type and scope, or only a policy precondition, now return
   `InvalidArgument`. Use the original read revision; a stale request must not be
   retried with a newer revision merely to force it through. See the
   [binding-deletion deployment requirement](#deployment-order-for-binding-deletion).
6. **A policy may be shared across Site and Rack scopes.** The former mixed-scope
   rejection is removed. Assignment to another empty scope can now succeed.
   Each event-type/scope slot still has at most one binding, and selection still
   prefers an enabled Rack policy, then an enabled Site policy, then the built-in
   fallback. Sharing does not change the policy's definition or enabled state.
7. **Source is a separate target strategy.** `COMPONENT` keeps value 1 and
   component-only resolution. `SOURCE` uses value 4 and can target a Component
   or a Rack source. Both strategies are supported for new policies; no legacy
   policy is broadened automatically. Upgrade every serving Flow instance
   before using Source. See
   [source strategy compatibility](#source-strategy-compatibility).
8. **Present empty Task selectors are rejected.** `ListTasks` previously ignored
   a Rack or component selector whose `id` was empty. Such requests now return
   `InvalidArgument` instead of listing Tasks without that restriction. Omit the
   selector when no target restriction is intended. Supported identifiers still appear
   in `applied_filters` in their original request representation after application.
9. **New stored actions require readers that support version 2.** New writes and captured
   snapshots use action schema v2 even when no resource-kind condition is set.
   Existing action-v1 data remains readable, but v1-only readers reject new
   records. Stop all v1-only readers before any upgraded writer starts; the
   [action-v2 rollout prerequisite](#action-v2-rollout-prerequisite) applies to
   ordinary writes and background snapshots as well as new features. A compatible
   decoder is required for rollback; preserving enum numbers does not provide
   stored-format compatibility.
10. **New policies require complete firmware windows.** All creation requests
    require both bounds or neither, even for disabled policies. Existing partial
    windows remain readable and unchanged when enabling, disabling, or updating
    descriptions. The stricter creation check does not run when decoding stored
    policies or handling snapshots. See
    [stored partial firmware windows](#stored-partial-firmware-windows).

Initial-state creation, additional list filters, and resource-kind conditions are
supported through the existing Create/List RPC names. Older servers can silently
ignore those fields; neither successful dispatch nor absence of `Unimplemented`
proves support. The [creation](#deployment-order-for-policy-creation) and
[listing](#deployment-order-for-policy-listing) deployment requirements apply.
The RPC-name replacements below describe caller migration; they are not
fallback adapters that preserve superseded behavior.

### Caller migration summary

Use the supported RPC names and generated request types below. These alternate
names are not registered by this service; update callers rather than falling
back to an operation with weaker preconditions.

| Previous caller API | Supported API and required adaptation |
|---|---|
| `CreateEventRuleWithState` | `CreateEventRule`; send `enabled` explicitly when the initial state matters. Omission defaults to disabled. |
| `QueryEventRules` | `ListEventRules`; use its `name`, `bound`, `enabled`, and `event_type` filters with `pagination`. |
| `SetEventRuleEnabled` | `EnableEventRule` or `DisableEventRule`; choose the RPC from the desired state and send only `rule_id`. |
| `DeleteEventRuleIfUnbound` | `DeleteEventRule`; all bindings must be removed or replaced first, including bindings to disabled policies. |
| `PutEventRuleBinding` | `CreateEventRuleBinding` for an empty slot, or `ReplaceEventRuleBinding` with the observed positive revision for an existing slot. Both return `EventRuleBinding` directly. |
| `DeleteEventRuleBindingIfRevision` | `DeleteEventRuleBinding`; the observed positive `expected_revision` is required, and `expected_rule_id` is an optional additional policy check. |

`UpdateEventRule` remains supported for description updates. `EnableEventRule`
and `DisableEventRule` also remain supported; none of these three RPCs is
deprecated. Renaming a policy, replacing its actions in place, cascading policy
deletion, and binding deletion without a revision are deliberately unsupported.
The deployment requirements below cover older servers that implement the same
method names with earlier behavior.

### Policy creation, reads, and state

Use `CreateEventRule` with `CreateEventRuleRequest` for policy creation. It is
supported and not deprecated. The optional `enabled` field sets the initial
state atomically with the definition; omission and explicit `false` create a
disabled policy. Explicit `true` creates an enabled policy. Creation validates
runtime compatibility in either state, including supported executors and target
strategies. Actions may include source-resource-kind conditions. Name uniqueness,
validation errors, and occupied-name conflict details apply to this single path.

`GetEventRule` reads a persisted or built-in policy by `rule_id`; an unknown UUID
returns `NotFound`. `GetEffectiveEventRule` requires `event_type` and exactly one
canonical inventory `rack_id` or `component_id`. It resolves the enabled Rack
assignment, then the enabled Site assignment, then the built-in fallback. These
reads do not change policies or bindings. An explicit binding read instead uses
`GetEventRuleBinding` and does not resolve fallback.

`ListEventRules` lists policies. Its optional `event_type`, `enabled`,
`name`, and `bound` selectors combine with AND before pagination. Omitted fields
impose no restriction; explicit `enabled: false` and `bound: false` remain active
selectors. Names match exactly and case-sensitively. Binding presence is independent
of enabled state; built-in rules are unbound. The response contains the matching
total and the requested page of persisted policies followed by built-ins, with
each group ordered by ascending rule UUID. Omitted pagination defaults to offset
0 and limit 100. The original v1 request fields keep their field numbers.

`v1.Flow/EnableEventRule` and `v1.Flow/DisableEventRule` are supported APIs.
Both accept a request containing only `ruleId`. Repeating the stored state is a
no-op that preserves `updated_at`. Enabling validates runtime compatibility;
disabling does not. Built-in policies are read-only.

### Policy names and creation retries

After request and policy-definition validation succeeds, `CreateEventRule`
returns `AlreadyExists` for an occupied name, including identical retries or a
valid request with a different definition or enabled state. Invalid requests can
return `InvalidArgument` before the name lookup. The existing policy is unchanged.
The conflict includes a `google.rpc.ResourceInfo` detail with `resource_type`
`event_rule` and the existing UUID in `resource_name`. Retrieve that policy and
compare its definition and enabled state before using it. State changes require
an explicit Enable or Disable call.

After a creation timeout, query `ListEventRules` with the original exact `name`
and omit enabled and binding filters. Select the persisted match (`read_only`
false), ignoring any matching built-in. Compare the definition and enabled state
before using its UUID: another caller may have created it, and even a full match
does not prove that the original attempt succeeded. An absent match does not
establish failure while the original request may still commit.

Deletion releases the name. A delayed request or retry can create another policy
with a new UUID after deletion; description and enabled-state changes do not
release it. Confirm the original attempt has finished before resubmitting or
reusing a name, and do not retry automatically across deletion or name reuse.

### List pagination and ordering

`ListEventRules`, `ListEventRuleBindings`, and `ListEventHandlings` take
`Pagination { offset, limit }`. Omission defaults to offset `0` and limit `100`.
When supplied, offset must be nonnegative and limit positive; an empty
`pagination: {}` is invalid. Handling pages also require limit at most `100`.
These three responses retain the full matching 64-bit count before pagination,
including when an offset beyond the last row produces an empty page.

Filters are applied before counting and slicing. Policy lists return persisted
policies first and built-ins second, each group in ascending UUID order. Binding
lists order Site before Rack, then by canonical Rack UUID, event type, and binding
UUID ascending. Handling lists order by `handled_at` and handling UUID descending;
Tasks within a handling order by creation time and Task UUID ascending. An offset
is relative to that request's snapshot; separate pages do not share a snapshot,
so concurrent writes can move rows between pages.

#### Large handling responses

`ListEventHandlings` limits the number of rows, not the serialized response size.
Each record includes its complete captured policy and Task list, so response
sizes vary. A grpc-go client defaults to a 4 MiB receive limit. If a page exceeds
the client's limit, the call fails with a size-related `ResourceExhausted` and
delivers neither the page nor `total_count`.

Retry that read with a smaller `pagination.limit`, keeping the same filters and
offset. For example, halve the limit and retry, stopping at `1`. After a
successful response, advance the offset by the number of returned records and
use `total_count` to determine whether more records remain. A later page can be
larger, so the same workaround may be needed again. Records remain complete;
the server does not shorten pages based on their byte size.

If a page with `limit: 1` still exceeds the receive limit, reducing the row count
cannot help. Increase the receive limit on the client making the Flow gRPC call,
for example with grpc-go's `MaxCallRecvMsgSize` call option. See the
[grpc-go receive-limit documentation](https://pkg.go.dev/google.golang.org/grpc#MaxCallRecvMsgSize).
Other proxy or transport limits can still apply independently.

### Upgrade impact for rule updates

This change intentionally narrows the earlier v1 `UpdateEventRule` contract:
renaming policies and replacing their actions return `InvalidArgument`
without mutation. `UpdateEventRule` remains supported for descriptions and is
not deprecated. Clients must stop sending rename or action-replacement requests
before upgrading. For action changes, create a new uniquely named policy and
replace the affected bindings using their observed revisions. To change a name,
create a replacement policy under the new name and rebind it.

The existing request shape remains decodable. Send `ruleId` and
`metadata.description`; omit `metadata.name`, or supply the existing name exactly
for legacy request builders. Omitted or empty description clears it. A different
nonempty name is rejected, even when that name is available. Supplying the legacy
`actions` alternative is always rejected. Invalid descriptions return
`InvalidArgument`; unknown policy UUIDs return `NotFound`, and built-in updates
return `FailedPrecondition`. No schema migration is needed for these restrictions;
existing policies and captured execution records remain intact. All writers must
be upgraded to enforce them: older binaries still allow definition edits, so
rolling back a writer restores that older behavior.

Description changes preserve the policy UUID, name, enabled state, event type,
actions, and bindings. All mutable updates return their own policy snapshot.
A description that is unchanged preserves `updated_at`; an actual change advances
it. Flow accepts empty descriptions and valid UTF-8 text without NUL bytes or
leading/trailing whitespace, with no description-specific length limit.
Enabled-state updates preserve existing descriptions, including long values.

### Stored partial firmware windows

Earlier Flow versions could store firmware actions with only `startTime` or only
`endTime`. Upgrade does not rewrite those policies, change their enabled state,
or remove their bindings. Reads preserve the stored bound; an enabled policy
remains eligible for processing under its existing runtime behavior.

Reading existing policies and handling snapshots preserves partial windows.
Enabling, disabling, or updating a policy's description also preserves its
existing window; these operations do not apply the stricter creation check.
Existing runtime and backend scheduling restrictions still apply.

Every new policy must specify both bounds or neither. This applies to gRPC
creation requests and internal manager calls, including creation in the disabled state.
To define a new policy, explicitly choose one of these forms:

- Supply the missing bound so both endpoints are valid, convert to nonzero whole
  Unix seconds, and the converted start precedes the converted end.
- Remove both `startTime` and `endTime` to request no firmware scheduling window.

Window validation does not guarantee backend scheduling support. `compute/nico`
ignores firmware windows because its Core update call has no scheduling
parameters; `compute/nicolegacy` requires both bounds to schedule an update.

Neither upgrade nor response conversion drops the stored bound or fills the
missing one automatically. `UpdateEventRule` cannot edit operation bounds because
actions are immutable. To change an existing policy's window, create a new policy
with a complete window or no window, then change the intended bindings using
their originally read revisions. A rejected create leaves existing policies and
bindings intact.

### Deployment order for policy creation

The [action-v2 rollout prerequisite](#action-v2-rollout-prerequisite) applies
before any upgraded writer starts, regardless of which request fields are used.
The caller requirements below also protect field interpretation.

Deploy the upgraded Flow service on every instance serving a Site before
deploying callers that rely on the requested
initial enabled state, resource-kind conditions, operation-rule overrides, or
the Source target strategy. `CreateEventRule` honors these fields on the upgraded
server. The policy and initial state are stored atomically; no separate activation
write is needed.

Older Flow servers implement the same RPC but can silently ignore `enabled`,
`condition.resourceKinds`, and `TaskOperation.rule_id`, creating a disabled policy,
a policy without the requested source restriction, or a policy that uses normal
rule resolution instead of the requested override. Requests that omit the
override keep normal rule resolution. Method availability does not establish
support, and an older server need not return `Unimplemented` or another unsupported-operation error.
Older servers reject the unsupported Source strategy; method availability does
not establish support for it. Do not route new callers to older Flow instances
during rollout. Stop or roll back those callers before rolling Flow back.
This RPC consolidation requires no
additional database migration; retain the policy-schema and unique-name upgrade
requirements documented above.

### Deployment order for policy listing

Deploy upgraded Flow on every instance serving a Site before deploying callers
that depend on exact-name or binding-presence filters.
`ListEventRules` enforces these selectors before computing the total and page.

Older servers implement the same RPC but can silently ignore `name` and `bound`,
returning a broader page and total without an unsupported-operation error. Method
availability does not prove filter support, and callers must not expect
`Unimplemented` to protect them. This matters for exact-name recovery
after a creation timeout and for lists intended to contain only unbound policies.
Do not route new callers to older Flow instances during rollout; stop or roll back
those callers before rolling Flow back. The added selectors require no database
migration.

### Deployment order for policy deletion

`DeleteEventRule` intentionally changes the earlier v1 cascading-delete behavior:
it rejects policies with any remaining bindings. Callers must remove or replace
all assignments before deletion. Disabling a policy does not make it deletable
while those bindings remain. An unbound policy is deleted successfully; its
captured handling records, policy snapshots, and execution plans are preserved.
No database migration is needed for this behavior change.

Deploy the upgraded Flow service on every instance serving a Site before
deploying callers that depend on unbound-only
deletion. Do not route those callers to an older Flow instance during rollout:
older servers implement the same `DeleteEventRule` method and can delete the
policy and its bindings together. Method availability does not prove support for
the new contract, and an older server need not return an unsupported-operation
error. Before rolling Flow back, stop or roll back callers relying on this
contract first.

#### Manual cleanup of bindings to previously retired Racks

Rack retirement by the earlier expected-inventory mirror could leave policy
bindings behind. The upgrade migration does not remove those bindings, and the
mirror skips Racks that are already retired. Such bindings still prevent policy
deletion: `DeleteEventRule` returns `AlreadyExists`, even for a disabled policy.

After upgrading every serving Flow instance, clean up only the bindings whose
Racks you have confirmed are retired:

1. Call `ListEventRuleBindings` with the policy's `rule_id` and
   `scope_type: EVENT_RULE_SCOPE_TYPE_RACK`.
   Inspect all pages using the response `total`. Omit the external `rack_id`
   filter, which requires the Rack to resolve in live inventory. See the
   [binding-list example](#read-and-list-bindings).
2. Check each binding's canonical Rack UUID in `scope.id` against inventory or
   retirement records. A missing `rack_external_id` alone does not prove that a
   Rack is retired. Preserve bindings to active Racks and all Site bindings.
3. For each confirmed retired Rack, call `DeleteEventRuleBinding` with the
   returned `event_type`, Rack `scope.type`, canonical UUID in `scope.id`, and
   the observed `revision` as `expected_revision`. You may also pass its
   `rule_id` as `expected_rule_id`. Use the
   [revision-checked deletion example](#replace-disable-unbind-or-delete).
   The canonical UUID avoids a live external-ID lookup. If the revision has
   changed, inspect the assignment again before deciding whether to delete it;
   do not substitute a newer revision just to force deletion.
4. Retry `DeleteEventRule` after removing the obsolete assignments. Any remaining
   binding still prevents deletion; the live-binding guard is unchanged.

### Binding creation and replacement callers

`CreateEventRuleBinding` remains supported with its create-only behavior and
binding response. The optional `event_type` adds verification without requiring
existing callers to supply it.

This intentionally changes two v1 error codes:
a missing destination policy returns `InvalidArgument` instead of `NotFound`,
and an occupied scope returns `AlreadyExists` instead of `FailedPrecondition`.
Callers inspecting these errors must accept the updated codes.

Deploy upgraded Flow on every serving instance before callers rely on the new
codes or event-type verification; older servers ignore `event_type` and retain the earlier codes.
Method availability does not establish support for these changes.

Use `ReplaceEventRuleBinding` with a positive observed revision
for replacement; it returns the binding directly. Both methods support sharing
policies across Site and Rack scopes. Both operations check their own
precondition atomically; do not retry a failed Create as Replace, or vice versa.

Deploy Flow with the replacement RPC before deploying callers that use it; an older server returns `Unimplemented`. Do not fall back to
an unconditional write or refresh the revision merely to force a stale change.

### Deployment order for binding deletion

`DeleteEventRuleBinding` requires a positive `expected_revision` from the
assignment the caller observed. This intentionally changes the earlier v1
contract: requests containing only event type and scope, or only a policy
precondition, now return `InvalidArgument` without mutation. Existing callers
must read the binding and include that revision before deleting it. The
`expected_rule_id` field remains optional as an additional check. No database
migration is needed for this RPC change.

Deploy upgraded Flow on every instance serving a Site before deploying callers
that rely on revision-checked deletion. Older servers implement the same RPC but
can ignore the preconditions and delete a newer assignment. Method availability
does not prove support, and callers cannot rely on `Unimplemented` as a rollout
guard. Do not route new callers to older Flow instances. Before
rolling Flow back, stop or roll back callers relying on this contract first.

The examples use gRPC reflection, which requires `--dev-mode`, and assume Flow
is listening without TLS on `localhost:50051`. Replace the example UUIDs with
IDs from your environment. Revisions such as `7` are illustrative: use the
revision returned by the binding read, without substituting a later revision to
force a change.

### List staged policies

To list disabled policies with no explicit bindings:

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "enabled": false,
  "bound": false,
  "pagination": {"offset": 0, "limit": 10}
}' localhost:50051 v1.Flow/ListEventRules
```

Omit `enabled` or `bound` to remove that restriction. For an exact-name recovery
lookup, supply `name` and omit enabled/binding filters, as described above.
Only use these selectors after meeting the
[listing deployment requirement](#deployment-order-for-policy-listing).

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

### Read a policy by UUID

Read the returned policy UUID, including its description and enabled state:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"}
}' localhost:50051 v1.Flow/GetEventRule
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
  "eventType": "hardware.leak.detected",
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

### Read and list bindings

Read the explicit Rack assignment and retain its `revision` for replacement or
deletion. This returns the binding even when its policy is disabled; an empty
slot returns `NotFound` rather than an inherited policy.

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "scope": {
    "type": "EVENT_RULE_SCOPE_TYPE_RACK",
    "rackExternalId": "rack-17"
  }
}' localhost:50051 v1.Flow/GetEventRuleBinding
```

A Rack response contains the canonical UUID in `scope.id`, leaves
`scope.rack_external_id` unset, and supplies the top-level `rack_external_id`
when inventory enrichment succeeds. Site scopes contain neither Rack identifier.
Use a Site scope with the same RPC to read the explicit Site assignment.

To list Rack bindings to one policy:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "eventType": "hardware.leak.detected",
  "scopeType": "EVENT_RULE_SCOPE_TYPE_RACK",
  "pagination": {"offset": 0, "limit": 10}
}' localhost:50051 v1.Flow/ListEventRuleBindings
```

All filters are optional and combine with AND. `rack_id` accepts an external Rack
ID and cannot be combined with Site scope. An unknown nonzero policy UUID or an
unknown external Rack ID returns an empty list; invalid input and unexpected
inventory failures still return errors. Built-in policies have no explicit
bindings. The response contains `bindings` and the matching `total`, including
assignments to disabled policies.

### Enable and verify the rule

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"}
}' localhost:50051 v1.Flow/EnableEventRule
```

Call `GetEffectiveEventRule` again with the bound rack or one of its component
IDs. Verify that the returned rule UUID is the custom rule UUID before enabling
a producer that can cause hardware side effects.

### Replace, disable, unbind, or delete

New integrations should create a replacement rule and replace the affected
bindings with `ReplaceEventRuleBinding` when changing a definition. Read each binding first and
retain its original revision for the replacement request. Delete the old
rule once it has no remaining bindings.
Every new policy requires both firmware window bounds or neither. Existing
partial windows remain readable and unchanged; see
[stored partial firmware windows](#stored-partial-firmware-windows).

For an existing Site assignment observed at revision `7`, select a replacement
policy with the same event type:

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "ruleId": {"id": "33333333-3333-4333-8333-333333333333"},
  "expectedRevision": "7",
  "scope": {"type": "EVENT_RULE_SCOPE_TYPE_SITE"}
}' localhost:50051 v1.Flow/ReplaceEventRuleBinding
```

To update the description without replacing the policy or rebinding it:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "metadata": {"description": "Shut down affected hardware after a leak"}
}' localhost:50051 v1.Flow/UpdateEventRule
```

Omit the name from new requests. An unchanged name is accepted for legacy request
builders; a different nonempty name returns `InvalidArgument`. Action changes
require a replacement policy. Description updates preserve captured event policies
and execution plans, including when the policy is bound and enabled.

To disable a rule without removing its bindings or canceling existing Tasks:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"}
}' localhost:50051 v1.Flow/DisableEventRule
```

To protect against deleting a replacement binding, read the assignment with
`GetEventRuleBinding` and retain its revision. Pass that original value as
`expectedRevision` to `DeleteEventRuleBinding`. You may also pass its policy UUID
as `expectedRuleId` for an additional check. A policy UUID alone cannot detect an
A-to-B-to-A replacement or deletion and recreation. Do not refresh the revision
just to make a stale deletion succeed.

A missing, zero, or negative revision returns `InvalidArgument` before deletion.
If supplied, the expected policy UUID must be valid and non-zero. After request
and scope validation succeeds, a changed revision or policy mismatch returns
`AlreadyExists` without deletion; an absent binding returns `NotFound`. External Rack
resolution precedes the binding check, so a lookup failure can be returned before
a binding mismatch or absence is checked. Older servers may ignore preconditions;
follow the [deployment requirement](#deployment-order-for-binding-deletion).

For example, if the original read returned the policy below and revision `7`,
delete that Rack assignment with:

```bash
grpcurl -plaintext -d '{
  "eventType": "hardware.leak.detected",
  "expectedRuleId": {"id": "22222222-2222-4222-8222-222222222222"},
  "expectedRevision": "7",
  "scope": {
    "type": "EVENT_RULE_SCOPE_TYPE_RACK",
    "id": {"id": "11111111-1111-4111-8111-111111111111"}
  }
}' localhost:50051 v1.Flow/DeleteEventRuleBinding
```

`DeleteEventRule` requires all bindings to be removed or replaced before
policy deletion. The policy is preserved when any binding remains. Successful
deletion does not rewrite or remove events and executions that already snapshot
that rule. To delete an unbound policy after removing its assignments:

```bash
grpcurl -plaintext -d '{
  "ruleId": {"id": "22222222-2222-4222-8222-222222222222"}
}' localhost:50051 v1.Flow/DeleteEventRule
```

### Query handling results

List retained decisions for one policy, optionally restricting them to captured
Rack context:

```bash
grpcurl -plaintext -d '{
  "filter": {
    "eventType": "hardware.leak.detected",
    "policyId": {"id": "22222222-2222-4222-8222-222222222222"},
    "rackId": "rack-17"
  },
  "pagination": {"offset": 0, "limit": 10}
}' localhost:50051 v1.Flow/ListEventHandlings
```

The response contains `handlings` and `total_count`. Records retain the original
policy UUID in `applied_rule_id`, the matched actions in `applied_policy`, the
source kind, observation and handling timestamps, and an authoritative
`handling_status`, `reason`, and `message`. Policy edits, disabling, rebinding,
or deletion do not rewrite that captured decision. A failed handling can have
no Tasks. The public `resource_id` is resolved from inventory at read time and
can be empty even though the record and its resource kind remain available.

If the response exceeds the client's receive limit, follow the
[large-response workaround](#large-handling-responses): retry with fewer rows at
the same offset. A single oversized record requires a larger client receive limit.

Filters combine with AND. An unknown nonzero policy UUID matches nothing and
does not require a live policy row. `rack_id` resolves an external ID in live
inventory before matching captured Rack context. Missing or retired Racks cause
a lookup error; records without captured Rack context cannot match it. Omit that
filter to include such records.

The optional `source` filter groups its required `type` and nonempty `id`.
Its type must be `EVENT_RESOURCE_TYPE_COMPONENT` or `EVENT_RESOURCE_TYPE_RACK`;
an empty `source` object is invalid. For example, this filter selects a Rack source:

```json
{"source":{"type":"EVENT_RESOURCE_TYPE_RACK","id":"rack-17"}}
```

Rack sources use external Rack IDs. Component sources use an external component ID
or BMC MAC that resolves uniquely across inventory; ambiguity returns
`FailedPrecondition`, and a missing source returns `NotFound`. `rack_id` does
not narrow source resolution. Omit `source` to include retained
records whose source no longer resolves. There is no handling-detail RPC or
separate event-rule Task-list RPC; use this list and `ListTasks` respectively.

### Query Tasks created by event rules

Use the ordinary `ListTasks` RPC with captured event-policy selectors:

```bash
grpcurl -plaintext -d '{
  "rackId": {"id": "rack-17"},
  "eventFilter": {
    "eventType": "hardware.leak.detected",
    "policyId": {"id": "22222222-2222-4222-8222-222222222222"}
  },
  "activeOnly": true,
  "pagination": {"offset": 0, "limit": 10}
}' localhost:50051 v1.Flow/ListTasks
```

Omitting `event_filter` includes ordinary and event-triggered Tasks. An empty
`event_filter: {}` selects all event-triggered Tasks; its populated fields combine
with AND and match captured provenance independently of live policies and
bindings. `policy_id` identifies the event policy, not a Task Operation Rule.
An unknown nonzero policy UUID matches nothing. Omitted `active_only` includes
terminal Tasks; `true` selects Waiting, Pending, and Running Tasks.

`rack_id` selects the Task's target Rack, independently of the triggering source
Rack. Despite the `UUID` wrapper, its `id` string is an external inventory Rack ID,
including UUID-shaped external IDs. `component_id` selects a target component.
A present empty Rack or component ID now returns `InvalidArgument`; earlier
servers treated that empty selector as omitted. Omit the selector explicitly
when no target restriction is intended. A valid combination targeting a component
outside the selected Rack returns no matches. Inventory selectors
require resources that still resolve in live inventory; omit them to query
retained Tasks by captured event provenance after retirement.

The response contains `tasks`, `total`, and `applied_filters`. The acknowledgement
preserves the requested Rack and component identifiers and event selectors;
callers relying on those selectors must verify it when serving Flow versions can
differ. Task pages order by creation time and UUID descending. Reports are
omitted unless `with_report: true`; this keeps ordinary list responses smaller.

## Errors and concurrent mutations

| Code | Meaning |
|---|---|
| `InvalidArgument` | Malformed input, unsupported event type or action capability, invalid rule or Rack scope, missing destination policy on binding writes, or a supplied binding event type that differs from the policy. |
| `NotFound` | Rule, binding, or effective-rule target does not exist. |
| `AlreadyExists` | Binding creation finds an occupied scope, policy name is occupied, binding revision is stale, a binding no longer references the expected policy, or `DeleteEventRule` finds remaining bindings. |
| `FailedPrecondition` | Built-in mutation, an unsupported stored format version, or an unconfigured event-rule manager. |
| `Internal` | Unclassified storage or dependency failure. |

`EnableEventRule` and `DisableEventRule` take only `rule_id`; they do not accept
an `enabled` field. The RPC name determines the desired state. Repeating the
stored state preserves `updated_at`. Enabling validates runtime compatibility;
disabling does not cancel existing work. Both return the policy snapshot written
by that request, even if another writer changes it before the caller receives it.

Description updates and enabled-state changes preserve each other's fields.
Concurrent writes to the same mutable field use last-write-wins semantics and
have no revision precondition. Actions, names, and event types cannot change
through the supported update RPC. A successful response describes that request's
write, rather than guaranteeing the policy is still unchanged when read later.

Binding creation, replacement, and deletion check their slot preconditions
atomically. Keep the revision read for the intended operation; a conflict does
not authorize refreshing it and overwriting a newer assignment. Callers that
require an administrative order across concurrent requests must coordinate it
outside this API.
