# Machine Write Locks

This reference covers network configuration persistence, VPC-DPU loopback
rendering, Discovery, IPv6 loopback backfill, and selected controller and Scout
writes. Each caller retains its locks until its transaction commits or rolls
back. These protocols do not establish a global order for all Machine lifecycle
operations.

## Network Configuration Persistence

`machine::try_update_network_config` and `try_update_network_config_for_created` share
`try_update_network_config_inner`. They borrow the caller's transaction.

The first statement conditionally updates the target's configuration and
version. A missing target, changed version, or failed caller-specific creation
or deletion guard returns `NotApplied`. The second statement materializes the
other group rows, locks them with `FOR NO KEY UPDATE` in C collation order, and
updates only those captured IDs. C collation matches native Machine ID order,
including `machine::find` with `for_update` used by
`handlers::dpu::lock_attached_dpus` for reprovisioning `Mode::Set`. The target
is locked first; only the other members follow ID order. A host-target writer
therefore holds the host before DPUs. This is not a global host/DPU lock order;
DPU-target `NOWAIT` breaks the opposing target-first cycle.

Host targets wait for the group rows. DPU targets use `NOWAIT`: a host writer
can already hold the host while waiting for the target DPU. Waiting for that
host while retaining the DPU would complete a cycle. SQLSTATE `55P03` remains
a database error, distinct from a version rejection. On any error, the caller
must roll back its entire transaction, including its earlier writes. Successful
callers commit target and group writes together.

Membership comes from `machine_group_member_ids`, which follows
`attached_dpu_machine_id` regardless of interface type, including `Bmc`. The
statement locks the exact Machine rows it updates, but does not lock the
interface graph. Callers that require fixed membership must retain their own
interface locks. Ordering adds a sort and materialization proportional to the
selected group. `machine::find(for_update)` also orders its selected rows with
C collation; callers select one ID or an explicit list, and an index in another
collation need not provide that order. No performance result is claimed.

The DPU-target writers are `PreparedDpuLoopback::attach` (Discovery and Site
Explorer machine creation) and IPv6 backfill. Host-target writers include
controller network/reset handling, primary-interface changes, VPC peering,
force-delete preparation, site-prefix changes, admin-interface repair, and
quarantine updates. These callers share the persistence helper; this reference
does not extend the nonblocking policy to host targets.

## VPC-DPU Loopback Rendering

`GetManagedHostNetworkConfig` takes the shared routing advisory before reading
the DPU configuration. When a provider address is missing, Core tries the host
and its DPUs in machine ID order with `FOR UPDATE SKIP LOCKED`. It captures the
DPU's creation time and commits before calling the provider.

After the provider replies, Core resolves the requesting DPU's non-BMC host link.
It takes shared locks in ID order with `FOR SHARE SKIP LOCKED` on every interface
owned by that host or attached to the requesting DPU, then tries the machine
group using that exact host ID. The lock set includes unowned and BMC interfaces:
changing only their ownership or type need not recheck an unchanged DPU foreign
key. Core checks the complete interface ID set again, requires the non-BMC host
link to remain present, and rejects another host attachment before reloading the
snapshot by the locked host ID. Machine foreign-key locks prevent another row
from entering the checked set after that check. This protects both
the requesting DPU's host link and the address-bearing primary Admin interface,
including a primary host NIC that is not DPU-backed. Address assignment and
Discovery cannot move or replace those links through attachment.

Both passes hold the shared routing advisory while reading the VPC configuration.
Validation rejects directly forbidden overlaps first. For remaining overlap
pairs, it locks the VPC rows to check routing isolation. It only checks and locks
VNI ownership if the isolation check passes.
The initial pass runs that check before trying the machine group. On a provider
reload, Core holds the interface and machine locks first. A busy sibling DPU
can therefore require a later poll. Inserting the loopback association also
takes foreign-key locks on the DPU and VPC until commit. All replicas use the
same saved backend binding for this pool. Switching a live binding would need
a migration that accounts for these different lock orders.

A tenant or service attachment also locks the Instance
with `FOR SHARE SKIP LOCKED` and checks its deletion state, network configuration,
and extension services. When an explicit tenant device locator selects the
prepared pair, Core then tries a shared lock on the host's `machine_topologies`
row and recomputes that DPU's locator with the rendered, locked interfaces.
Insecure Discovery can replace NIC topology without an interface lock; this
check rejects a changed locator and retains the topology through attachment.
The host Machine lock prevents insertion of a missing topology row through its
foreign key. These topology locks are nonblocking too. Integrated takes the
Instance lock when allocating a missing service loopback. A busy group,
topology, or changed Instance ends the attempt.

Core rechecks the DPU's creation time before marking the allocation attached
in the transaction that inserts the DPU-VPC association. If the first render
sees the host or DPU in `ForceDeletion`, Core reloads the configuration under
the machine locks before requesting an address. Both machines must be in
`ForceDeletion`, the host must have selected Admin networking with
`force_delete_requires_admin_ack` set to true, and this DPU must still owe an
acknowledgement for the host configuration version.

The DPU can need its Admin loopback for that acknowledgement. If the
force-delete caller allowed orphaned DPF resources, a secondary DPU can still
render a service port. If that port selects a new grant, Core locks the
Instance and checks that the active attachment belongs to this DPU before
requesting the address and again before attaching it. A port that reuses the
Admin IPv4 address from the same render takes no additional Instance lock.
Tenant interfaces cannot attach new
provider grants during force deletion. Final cleanup removes every VPC-DPU
association for that machine lifetime. Integrated frees each address in the deletion
transaction. With a provider, recovery returns the grant after commit.

Core sets the 30-second provider deadline at GET entry. The entire first
render uses the ordinary transaction and caller deadline, including queries
after it finds a missing pair. Once that render returns, provider preparation
and reloads use the time left. A poll whose pairs are all saved takes no
topology locks here.
A PostgreSQL statement timeout during reload can return `Internal` before
the request reaches its own deadline.
The foreground lifetime is captured under the first preparation lock, rather
than at RPC arrival. The reload must still render the pair on that captured
lifetime before attachment.

## Discovery

`handlers::machine_discovery::discover_machine` owns the outer transaction for
interface association, topology, loopback allocation, and initial host state.
Its admin segment advisories precede interface row locks. Host interface writes
precede `PreparedDpuLoopback::attach`, whose missing-loopback path already tries
the group through `machine::try_lock_group_for_update`. A rejected try retains
the existing `FailedPrecondition` retry response. Any database `55P03` returned
by attachment rolls back the entire outer transaction and returns `Unavailable`.
A membership change after initial admission can make the final group write
encounter a newly busy member.

An unowned link can reuse an existing predicted host. Association takes only a
foreign-key `KEY SHARE` lock, compatible with the `FOR NO KEY UPDATE` lock
from `machine::update_reboot_requested_time`. Complete loopbacks can also skip group admission. Before
`machine::update_state`, Discovery therefore tries the selected host with
`try_lock_by_id_for_no_key_update`, then tries its history-retention advisory
with `try_lock_machine_state_history`. A missing or busy host, or a busy history
advisory, rolls back the complete attempt and returns `Unavailable`. Both
acquisitions are nonblocking because Discovery already holds interface and
possibly Machine writes.

The history advisory uses the same Machine ID and table identity as the
`machine_state_history_keep_limit` trigger. Successful admission retains its
locks through the Discovery commit. It does not change Discovery's identity
checks or the DPU set selected by `update_state`. An earlier host foreign-key
check can still wait behind `FOR UPDATE` before these try-locks are reached.
`update_state` also takes blocking row/history dependencies for attached DPUs.
The retained standalone-DPU force-delete/history cycle belongs to
[force-delete preparation](https://github.com/dsx-ai-factory/infra-controller/issues/8909);
other Discovery/destructive-state interactions remain in
[the separate lifecycle follow-up](https://github.com/dsx-ai-factory/infra-controller/issues/8788).
These selected host checks do not establish nonblocking admission for every
Discovery dependency.

Backend preparation cancellation runs after the entity transaction ends.
Admin address repair starts in a separate transaction after commit; its failure
does not reject an already committed Discovery. Client retries start a fresh
request and can collide again; there is no fairness guarantee.

## IPv6 Backfill and Pool Growth

`carbide_site_explorer::dpu_loopback::update_dpu_loopback_ips_v6` scans IDs,
then prepares each DPU's IPv6 allocation through its configured backend outside
attachment transactions. Its complete ownership lookup has a five-second budget,
including connection acquisition and an Integrated reservation-row lock wait.
Remote request persistence and provider resolution keep their shared allocator
budgets. Integrated pools with no stored inventory remain optional. An
acknowledged remote definition makes the pool configured even when it allows no
values. Exhaustion or provider unavailability is then an allocation error.

Each DPU gets at most three fresh attachment transactions without backoff. Each
attempt reloads configuration and version. After locking the target, it reloads
the OVS restart acknowledgement flag, which the agent can clear without changing
that version. A missing row, an existing IPv6 loopback, or visible committed
`ForceDeletion` needs no new attachment.
Integrated allocation reserves a value in the attempt. Remote preparation already
reserved its value. The attempt tries the eligible target with
`FOR NO KEY UPDATE NOWAIT`. The lock query excludes `ForceDeletion`. The final
write checks captured creation time, deletion, and version again. A rejected
compare-and-swap rolls back the Integrated reservation or remote attachment.
Remote preparation survives these retries. Unused preparation is cancelled after
the entity transaction ends. Target or group `55P03` rolls back the whole attempt
before another query or retry. This prevents a reservation from being retained
while waiting for Discovery's group, which can itself need that pool row.

After three lock/version/lifetime failures, later independent DPUs still get an attempt.
Unfinished allocation or cleanup work for one DPU's owner slot also allows later
DPUs to proceed. The pass returns the first such failure. For exhausted attachment
attempts, that is the last error for that DPU. A later version or machine-lifetime
rejection can replace that DPU's earlier lock error. Provider, pool-configuration, deadline, and
other database errors stop the pass while preserving earlier DPU commits.
Ownership lookup contention (`55P03`) is collected while later DPUs are tried. A preparation
failure is ignored when a deletion recheck confirms committed `ForceDeletion` or
an absent DPU.
A completed IPv6 attachment also makes a competing owner-slot error harmless.
If deletion cancels preparation before attachment, a deletion recheck skips that
DPU after rollback so later DPUs can proceed. If the same ID has been re-created,
the pass records the old request's error and continues with the remaining DPUs.
A failed or cancelled recheck takes precedence and logs the preparation failure.
A later invocation reloads all state.
Cancellation interrupts scan acquisition, deletion pre-checks, and active attempts,
then exact unused-preparation cancellation runs under its own bounded cleanup
operation. Dropped SQLx statements may finish before queued rollback. Cleanup
follows that transaction, and an already completed commit remains durable.
Failure to save cancellation is logged. It does not replace the attachment
result, so a pass can succeed while an unused request awaits deadline recovery.
Scan and attachment transactions cap each statement at five seconds, preserving
any shorter database setting. The attachment limit includes Integrated
reservation-row waits. A statement-timeout error stops the pass. This limit does
not by itself bound connection acquisition or lost replies. The scan, each DPU's
attachment (including up to three attempts), and each standalone deletion or
completion recheck also have separate five-second client deadlines, including
connection acquisition. Cancellation interrupts those steps, and unused
preparation cleanup runs after the timed-out transaction is dropped.
There is no fleet-wide processing deadline. Duration scales with missing DPUs.

`handlers::resource_pool::grow` first calls the registry's shared growth operation.
Integrated definitions and bindings commit together. Remote growth waits for the
provider's definition acknowledgement. Backfill reads eligibility in separate
transactions and must see that committed inventory or acknowledged definition.
A returned `55P03` becomes `CarbideError::Ipv6LoopbackBackfillContended`, returning
`Unavailable` with `NICO-API-503` and explicit committed-growth text. Other errors
retain their original status and typed source. `nico-error-mitigation` adds
committed-growth context without replacing their original guidance. Integrated
capacity exhaustion returns `ResourceExhausted`, exhausted version conflicts or a
vanished pool return `FailedPrecondition`, and other database failures return
`Internal`. Remote failures and cancellation/deadlines retain their shared error
mapping. All these post-growth failures leave committed capacity and earlier DPU
updates intact. Check current capacity and remaining assignments before retrying.

API startup calls the same backfill from `setup.rs`, logs a failure, and continues
without scheduling a later pass. A busy DPU can therefore remain without an
IPv6 loopback until another startup, pool-growth request, or DPU rediscovery.
This is best-effort reconciliation with bounded retries, without eventual-completion or
fairness guarantees.

## Controller Completion and Scout Reports

`machine::try_prepare_managed_host_transition` admits terminal DPU reprovision
completion, managed-host reset initiation, and Scout firmware reports. It tries the host history advisory and
host `FOR UPDATE` lock, then checks the captured controller version. The strong
host lock fences new interface ownership references through their foreign key.
It also tries every existing host interface, including BMC interfaces, because
attachment and interface-type changes need not update the host version.

After those locks, admission compares the distinct non-BMC attached DPU IDs
with the captured set. For each DPU in C collation order, it tries history and
`FOR UPDATE`. These are the dependencies that `try_update_controller_state`
uses when it saves the host transition and propagates it to attached DPUs.
Admission writes no state or history. Successful callers retain the transaction
through their authorization checks, writes, and commit.

Contention retains the acquired prefix until the caller rolls back the entire
attempt. Only then can `wait_for_managed_host_transition_lock` wait for the
reported resource in a separate transaction. That transaction releases its lock
before returning. A retry reacquires and rechecks every dependency. Missing host
or DPU rows, a changed host version, or changed DPU membership invalidate the
captured transition. Interface contention or removal causes a fresh admission
attempt; the captured transition can still be valid if its DPU set is unchanged.
The nonblocking guarantee applies to row and advisory locks. PostgreSQL relation
locks can still block a query while earlier locks remain held until cancellation
or rollback. Database errors remain errors. The protocol provides no fairness guarantee.

### Terminal DPU Reprovision Completion

The controller captures the full host state, version, and distinct DPU request
set before requesting the terminal host reboot. The device request runs outside
the completion transaction. After admission, completion reloads and compares the
full host state and every optional DPU request, including restart timestamps.
A replaced request invalidates completion even when the host version is unchanged.
The next state uses the current host reprovision request.

A successful return from terminal power control is retained across database
admission retries in the same controller invocation. This preserves the existing
power-control behavior; it does not establish that every successful return sent
a reboot. The handler clears the admitted requests, and the framework saves any
queued reboot receipt, state transition, and histories in that same transaction. The
controller invocation owns the deadline and cancellation. A later invocation
can request another reboot; this does not provide exactly-once device execution
across cancellation or restart.

### Heartbeat Timeout and Reset Admission

Heartbeat timeout handling tries non-key host and selected DPU row locks and
locks one current non-BMC attachment as a membership witness. It then rechecks
the host version, DPU observation, and health report. Busy or missing dependencies
roll back and defer to ordinary scheduling without persisting an outcome or
immediately requeueing. A changed token or an observation that no longer qualifies
invalidates the iteration. The timeout report and framework outcome share the
admitted transaction. Ordinary polling adds no locks.

`machine::try_start_managed_host_reset` uses complete host/interface/DPU transition
admission: it checks the captured controller version after trying the host row,
then admits the interfaces and DPUs. It rereads the version and full typed reset
request before stamping. It stamps only the matching unstarted request, retaining the pending
force-delete guard. Contention rolls back and defers without framework writes;
stale inputs invalidate the iteration. The caller must save its controller
transition in the same transaction. If restart verification accepted a host or
DPU restart earlier in the pass, its guarded bookkeeping commits in a separate
framework pass before reset admission. Deferral can discard observational
health-history samples; a successful later pass records the current aggregate.

### Scout Firmware Results

`ReportScoutFirmwareUpgradeStatus` rejects a wrong waiting state or task ID before
reading DPU dependencies. Complete transition admission then validates that host
version and the selected DPU set under retained locks. A rejected attempt rolls
back before waiting and reloads authorization on retry. The version-checked write
saves the result and propagates state and history to attached DPUs atomically.

The database operation has a 300-second handler limit from entry. A valid, shorter
`grpc-timeout` measured from request ingress takes precedence. An absent or
malformed timeout leaves the handler limit in effect. One deadline includes pool
acquisition, admission, isolated waits, retries, writes, and commit. When this
handler's timer expires it returns `DeadlineExceeded` with `NICO-API-504`. SQL
cancellation received after that deadline has the same status. A shorter operator
limit or administrative cancellation received before the deadline remains a database
error with Core operator metadata. Client
transport and API admission timers can expire earlier and return their own errors;
Scout's client does not send a `grpc-timeout` header by default.

Completed business rejections roll back and return healthy connections. Abandoned
Scout and isolated-wait sessions discard their connections, releasing
local pool capacity without waiting for PostgreSQL rollback. Each transaction
caps statements by its remaining handler budget at setup plus at most one
millisecond for rounding, preserving a shorter
nonzero operator limit. A disconnected backend can remain until its statement
ends or that cap expires. The limit is per statement, not a server transaction
deadline. A timeout after dispatching COMMIT can leave a durable result even if
the caller sees an error. Immediate controller wakeup happens after successful
commit, outside this persistence budget; periodic scheduling still discovers a
result when that wakeup is skipped.
