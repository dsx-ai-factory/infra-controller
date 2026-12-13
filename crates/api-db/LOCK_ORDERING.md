# Machine Network Write Locks

This reference covers network configuration persistence, VPC-DPU loopback
rendering, Discovery, force deletion, and IPv6 loopback backfill. Each caller
retains its locks until its transaction commits or rolls back. These protocols
do not establish a global order for all Machine lifecycle operations.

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
checks or the DPU set selected by `update_state`. An earlier host or DPU
foreign-key check can still wait behind `FOR UPDATE` before these try-locks are
reached, including the strong DPU locks taken by force-delete preparation.
`update_state` also takes blocking row/history dependencies for attached DPUs.
The standalone-DPU force-delete/history cycle is addressed by the
[force-delete preparation protocol](#force-delete-machine-preparation);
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

## Force-Delete Machine Preparation

`handlers::machine::prepare_force_delete_machine_phase` owns the private retry
loop and Machine transaction. Each attempt takes the shared routing advisory,
reruns `host_query`, and resolves the current host or orphan. A managed host
retains a strong host row and all existing host interfaces, including `Bmc`.
The host lock fences new owner references; interface locks stabilize existing
attachment and classification. A mutable query is checked again after admission.
For graceful service-network removal, the retained Instance is locked before
the host, matching service activation.

Conclusive host refusals precede admission of queried and unrelated DPU rows.
When a host interface is busy, the host row lock protects the type, Instance,
and DPF checks before refusal. Mutable selectors and a queried DPU's host link
are checked again before returning that error. Attempts that continue admit and
refresh the queried DPU before rechecking its type consent and alias. Outside
graceful service-network removal, DPUs selected through non-BMC host interfaces
take `FOR UPDATE` in Machine ID order to fence new attachment foreign keys. This
upgrades the queried DPU's initial `FOR NO KEY UPDATE` lock too. Their state
versions are reloaded, and the refreshed cohort is sorted again for history
acquisition.
A queried DPU that moved causes fresh selection. Only
Machines that will advance to `ForceDeletion` need the history advisory;
graceful removal and polls of terminal state do not write history.

A terminal poll tries strong DPU and attachment admission. If a row is busy or
the references changed during admission, it can use the committed pending Admin
observation when the host and all its DPUs are already in `ForceDeletion`, Admin
networking is selected and the host has recorded its acknowledgement requirement.
When admission succeeds, the poll checks for conflicting owners even while
acknowledgement is outstanding.
An attempt using that pending observation performs no DPU state or network write
and returns pending even if an acknowledgement arrives later. Ordinary preparation bookkeeping still runs;
final cleanup requires a later attempt that acquires the required DPU locks.
Even when no Admin acknowledgement is required, cleanup must first admit the
current DPU rows and confirm their state. A busy DPU can therefore delay cleanup
or exhaust the preparation deadline with `wait_for_instance_dpu=false`. That flag
controls waiting for an acknowledgement; it does not bypass database exclusion.

Attempts that record or resume `ForceDeletion`, except the committed pending
Admin observation above, also call `try_lock_dpu_attachment_interfaces` for every
selected DPU. This admits all existing interface references, including `Bmc`,
after the DPU rows and before the history advisories. The interface locks prevent
references from changing owner or classification until commit.
`check_force_delete_dpu_ownership` then rejects a non-BMC reference owned by any
Machine other than the selected host or the DPU itself with `FailedPrecondition`,
even when the request permits Instance or instance-type deletion. Unowned
interfaces do not establish ownership. References through `Bmc` interfaces are
allowed and remain locked until commit. They do not select a DPU for deletion.
Successful cleanup clears the DPU reference on surviving interfaces;
`delete_bmc_interfaces` can instead remove eligible captured BMC rows.

This protects against deleting a DPU that Discovery has also associated with a
second host; see
[DPU ownership during force deletion](https://github.com/dsx-ai-factory/infra-controller/issues/10066).
Discovery rechecks the discovered DPU through `MachineCreationIdentity::check`
after association. If preparation commits `ForceDeletion` before Discovery reaches
that check and the same DPU lifetime still exists, the check rejects the
association. Waiting for a preparation lock alone does not prove that state committed: preparation can
roll back and release its locks. If Discovery commits a conflicting non-BMC link
first, a preparation attempt that reaches the ownership check refuses deletion
while that link remains. Graceful removal can return earlier, as described below.
Before retrying, correct the unintended association and verify that `host_query`
still selects the intended host or orphan DPU. A fresh request by DPU ID resolves
its current host again and can select a different host and its DPUs.
This does not settle Discovery's treatment of a host already in `ForceDeletion`
or replacement DPUs; those remain in
[the separate lifecycle follow-up](https://github.com/dsx-ai-factory/infra-controller/issues/8788).

An orphan DPU requires a strong row lock to fence new attachment references.
`try_lock_dpu_attachment_interfaces` also locks existing references, including
`Bmc`, before rechecking host ownership. First-association Discovery can retain
that DPU row while preparing history; force deletion releases its other locks
before waiting for the row. DPU-owned OOB/BMC cleanup remains a later phase;
these attachment locks do not promise a frozen snapshot of all cleanup inputs.

Service termination tries the strong locks for its current network group,
including BMC-only peers, and retained endpoint DPUs once, then writes with those
locks held. A busy row or lock upgrade rejects
the whole attempt. Already terminating attachments need no new service-termination
locks. Graceful removal leaves DPU admission to these write helpers, so a poll
by host ID does not acquire DPU locks merely to return the pending response. An
actual Admin-network write separately admits the exact network group with
`FOR NO KEY UPDATE`, including BMC-only peers outside the state-transition set.
Graceful removal can commit service termination, IB retirement, an Instance
soft-delete marker and Admin-network intent, then return `all_done=false` before
a later poll reaches the DPU ownership check. An ownership refusal on that later
poll does not undo these earlier changes.

Outside the terminal pending fallback above, detected row or advisory contention
on a Machine, history, interface, Instance or written network-group dependency
causes full rollback, including pending state
and configuration writes. Only then
does `wait_for_force_delete_lock` wait for that one dependency in an isolated
transaction. Non-key waits remain compatible with foreign-key `KEY SHARE`.
Changed or missing dependencies restart selection and consent checks. A literal
predicted ID selected before a wait returns `NotFound` if that key disappears:
Discovery can rename it to a stable ID, so absence does not prove deletion.
An initially absent target still returns successful completion. Routing,
shared service selectors, suppression deletion and IB retirement still use their
existing blocking operations under the preparation deadline. `SKIP LOCKED`
avoids row waits, but its statement can still wait for a relation lock while
retaining earlier locks; the preparation deadline also bounds that wait.

Preparation is limited to 300 seconds from handler entry, or a shorter valid
`grpc-timeout` measured from listener receipt, including earlier queue waits.
Direct handler calls without the receipt extension start that clock at entry.
The handler accepts one to eight decimal digits followed by `H`, `M`, `S`, `m`,
`u`, or `n`, including zero; missing or malformed metadata keeps its preparation
cap. This is the handler's policy: admission middleware and clients have their
own parsing and whole-request limits, which can expire earlier or during cleanup.
When the preparation timer wins, it returns `DeadlineExceeded` with `NICO-API-504`;
an enclosing timeout can return a generic `DeadlineExceeded` without that code.
An isolated lock wait's SQL cancellation delivered at or after the preparation
deadline uses the same deadline status. Cancellation before that deadline and
unrelated database errors retain their database error status.

`DbSessionGuard` owns each preparation or wait connection before `BEGIN` and
returns it after an answered commit or rollback, or through SQLx's queued rollback
when a completed attempt found no target and made no changes. Cancellation discards the
session and releases local pool capacity without waiting for SQLx cleanup.
Each transaction caps subsequent statements using the remaining preparation
budget, preserving a shorter nonzero operator limit. This is a per-statement
server bound, not an absolute transaction timer. PostgreSQL may retain an
abandoned session and its locks after local capacity is released; replacement
connections can temporarily exceed the pool's configured connection count.
A timed-out in-flight commit still has an ambiguous result.

The Machine phase preserves creation identities, consent, Admin acknowledgement
requirements, source-specific suppression cleanup and retired IB ownership.
External, Instance and resource cleanup follow commit outside the preparation
cap, but remain subject to their existing whole-request and operation limits.

## Final Force-Delete Cleanup

`force_delete_cleanup_txn` takes its existing segment, exploration and interface
locks, then uses `lock_force_deleting` to take `FOR UPDATE` on the captured Machine
rows and check their creation identity and `ForceDeletion` state.
These acquisitions can wait. With those locks held, it calls
`try_lock_dpu_attachment_interfaces` for each DPU whose identity is still current.
This catches references added between the interface scan and Machine admission
without waiting on a busy interface while holding its DPU.
A busy or changed reference returns `FailedPrecondition` and requires a retry.
The transaction then repeats `check_force_delete_dpu_ownership`. Only the
still-current captured host is allowed as an owner. If that host was removed or
replaced, the check permits no host owner for a surviving captured DPU; a
replacement with the same host ID can therefore cause a refusal. A conflicting
owner requires association repair and target verification before retrying. This
also catches a `Bmc` reference reclassified after preparation committed.

Refusal rolls back the final transaction, preserving its Machine and interface
rows. Earlier Instance removal, tenant loopback release, UFM unbinding, DPF
cleanup, BIOS unlock, UEFI password clearing and any host restart are not undone. DPF host cleanup can
remove devices listed on its DPUNode as well as the captured devices passed by
Core. Optional `delete_bmc_credentials` processing follows a successful final
transaction.

These `FailedPrecondition` errors return to the caller. A fresh RPC repeats
selection and preparation and revisits later cleanup only if preparation permits
it; it does not resume at the failed statement. The handler's deadlock and
serialization retries repeat only the final database transaction. Inspect current
state and verify the intended target before retrying after an error. Later work
and API restarts do not have an atomicity or exactly-once guarantee.
