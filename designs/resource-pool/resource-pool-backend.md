# ResourcePoolBackend Execution and Recovery Contract

## Status and Scope

This design specifies the implementation contract for [P01: execution, ownership, and recovery](https://github.com/dsx-ai-factory/infra-controller/issues/7130), part of [ResourcePoolBackend foundations](https://github.com/dsx-ai-factory/infra-controller/issues/7129). It addresses the external VNI and route target requirements in [issue #6249](https://github.com/dsx-ai-factory/infra-controller/issues/6249).

The contracts below guide the implementation across the planned PRs. The Existing Boundaries section records the baseline at revision `b4075867e725d272e41710adac394bce0e469e35`; later sections identify the work that implements each contract. Adding allocation records does not move allocations between backends or enable remote pool selection.

The [shared operations and startup prerequisite](https://github.com/dsx-ai-factory/infra-controller/issues/8297) provides typed allocation, ownership lookup, cleanup, registration, and API-owned recovery tasks. [VPC adoption](https://github.com/dsx-ai-factory/infra-controller/issues/7140) uses them for VPC creation and deletion through the API, and [SPX partition VNIs](https://github.com/dsx-ai-factory/infra-controller/issues/8522) uses them for Spectrum-X (SPX) partition creation and deletion. [Configured VPC creation](https://github.com/dsx-ai-factory/infra-controller/issues/8432) also uses the shared operations, committing one VPC at a time so startup can resume after partial failure. Refer to the crate README for [VPC routing adoption and public activation status](../../crates/resource-pool-api/README.md#conformance-and-implementation-boundaries), including the [activation boundary](https://github.com/dsx-ai-factory/infra-controller/issues/8566).

The release boundaries are:

| Milestone | Deliverable | Activation |
| --- | --- | --- |
| v2.4 | Integrated adapter, shared protocol, durable recovery, and a tested VPC path | Reject remote pool selection before provider calls or binding, seed, and growth writes |
| v2.5 | Complete gRPC lifecycle support for every existing pool, caller recovery, and external route targets | Explicit per-pool opt-in after qualification |
| v2.6 | Standalone PostgreSQL and REST backends | The same lifecycle and conformance contract |

The planned v2.5 P25 activation task must provide a safe, tested recovery procedure for an invalid saved `Define` request. Protocol v1 cannot replace or cancel that pending definition. The [provider API's registration contract](../../crates/resource-pool-api/README.md#rejected-definitions) describes this unresolved activation requirement.

Every release preserves Integrated behavior for unchanged deployments. No new configuration, credentials, required API field, or manual allocation conversion is needed. Merely defining a named backend does not move any pool.

Live allocation migration between authorities, expiring reservations, vendor-specific provisioning, and a public asynchronous creation API are separate work. Synchronous creation retains existing later resource and fabric readiness stages.

## Existing Boundaries

The following source paths establish the compatibility baseline:

| Boundary | Source | Behavior to Preserve |
| --- | --- | --- |
| Typed pool descriptor | [Model](../../crates/api-model/src/resource_pool/mod.rs) | `ResourcePool<T>` holds a name and runtime value type; it does not own a connection |
| Allocation and release | [Database allocator](../../crates/api-db/src/resource_pool.rs) | Writes borrow `PgConnection`; Integrated success does not need a separate connection or commit |
| Seed definitions | [Definition model](../../crates/api-model/src/resource_pool/define.rs) | Stored definitions record the seed or backfill declaration; they are not a complete history of growth |
| InfiniBand PKeys | [Startup](../../crates/api-core/src/setup.rs), [fabric configuration](../../crates/ib-fabric/src/config.rs) | Fabric `pkeys` ranges add missing values on every startup; they bypass ordinary pool snapshot reconciliation |
| VPC creation | [VPC handler](../../crates/api-core/src/handlers/vpc.rs) | VNI allocation and entity insertion share one transaction |
| Multiple allocations per owner | [VPC-DPU loopbacks](../../crates/api-db/src/vpc_dpu_loopback.rs) | One DPU owns distinct loopbacks for different VPCs in the same pool; interfaces share each pair |
| Controller cleanup | [Network segment controller](../../crates/network-segment-controller/src/handler.rs) | Drain precedes local release and deletion |
| Cross-process work | [Work locks](../../crates/api-db/src/work_lock_manager.rs) | A renewable work lease can fence a short database transaction; it cannot fence an external effect |
| Conditional writes | [Database contracts](../../crates/api-db/src/lib.rs) | A failed ownership condition returns an explicit result |

A transport adapter cannot extend the entity transaction into another authority. Remote reservation can commit while the Core transaction fails or the reply disappears. Durable intent and conditional attachment therefore belong to the shared service.

## Crate and Execution Boundaries

Keep `ResourcePool<T>` in `api-model`. Add the service and backend selection in `crates/resource-pool`, below `api-core` and the controller crates. Keep SQL functions in `api-db`.

The dependency direction is:

```text
api-core and controller crates
    -> resource-pool
        -> api-db -> api-model
        -> api-model
        -> resource-pool-api (provider messages and gRPC bindings)
```

Neither `api-db` nor `api-model` depends on `resource-pool` or `api-core`. Backend-neutral values and the shared allocation model belong in `api-model`; SQL persistence belongs in `api-db`. The service owns client reuse, dispatch, recovery, and semantic error translation. `api-core` maps those errors onto its public API.

Existing composite database helpers cannot call the new service without creating a dependency cycle. Move backend orchestration to their caller, or split the helper into its SQL mutations and the caller's lifecycle work. Preserve Integrated transaction ownership when making that split.

### ResourcePoolBackend

Use `ResourcePoolBackend` as an explicit execution choice with `Integrated` and `Grpc` variants. Its Integrated adapter provides transaction-only `allocate`, `allocate_exact`, and `release` methods that forward to the existing SQL functions. The shared `ResourcePoolWithBackend` interface separates allocation preparation from entity writes for either backend. Its foreground `prepare_exact_allocation` selects a value from either assignment partition without changing that value's mode; controllers use `prepare_request` for automatic or requested manual values. Remote execution uses a provider client, initially gRPC. Standalone PostgreSQL and REST use the same execution contract because they commit independently of the entity transaction.

[P02: library foundation](https://github.com/dsx-ai-factory/infra-controller/issues/7131) introduces the Integrated adapter and `ResourcePoolWithBackend<T>`, a borrowed association between a typed pool and its selected backend. It changes no production caller. The association does not resolve configuration or establish persisted authority; [P03](https://github.com/dsx-ai-factory/infra-controller/issues/7132) owns those responsibilities. [P04](https://github.com/dsx-ai-factory/infra-controller/issues/7133) supplies the provider's gRPC schema, generated bindings, and reusable checks. [P05](https://github.com/dsx-ai-factory/infra-controller/issues/7134) adds NICo's client adapter; [the conversion library](https://github.com/dsx-ai-factory/infra-controller/issues/7634) connects provider values to its existing pool models.

The operations have different execution contexts:

| Execution Path | Inputs | Transaction Ownership |
| --- | --- | --- |
| Integrated allocate, exact allocate, and release | Typed handle, caller's mutable `PgConnection`, existing owner identity, selection | Caller begins and commits; Integrated adapter methods forward to existing SQL |
| Remote `Allocate`, `AllocateExact`, `Recover`, `Cancel`, `Lookup`, and `Release` | Immutable operation or allocation identity, effective eligibility, provider client | No entity transaction or borrowed database connection crosses the provider call |
| Remote attachment | Validated assignment and durable operation identity | Short local transaction changes entity and operation atomically |
| Pool inspection | Resolved binding and capability | Local read or bounded provider call; unavailable is distinct from empty |

Do not use one method with an optional transaction argument. Choose the pool and resolve its binding under the caller's required locks. Integrated work can continue in that transaction. For Remote work, persist the selected binding and intent, then end the transaction before dispatch. Attachment revalidates the selection against current tenant and routing state; a changed selection requires cancellation and a new attempt. A Remote method must not accept a database executor as an unused parameter.

The shared interface selects a typed pool through `ResourcePoolRegistry::select`. Call `prepare_allocation` after ending the selection transaction and before starting the entity transaction. Remote preparation commits its request, waits for the provider, and returns an `Allocation` with a bounded foreground completion deadline. Its `allocate` method reserves Integrated inventory or attaches the remote result in the caller's entity transaction. The caller repeats admission checks, validates consumer-specific policy, and saves the entity before committing. If completion fails, roll back and call `Allocation::cancel`.

Controllers can use the lower-level `prepare_request` method to get a `PreparedAllocationRequest` and commit their creation record and allocation request together before provider work. After committing, `resolve` returns the same `Allocation` type as `prepare_allocation`. Ownership lookup returns an `OwnedAllocation`; its `release` method frees Integrated inventory or saves remote release intent with entity deletion, without provider I/O. Callers retain their existing drain and retention checks.

Before discarding a controller's saved creation IDs, call `ResourcePoolRegistry::request_cancellation` in a bounded transaction under the same creation lock used for preparation. Participating attachment and removal paths acquire the creation lock before allocation row locks, which remain held until commit or rollback. Replacement outside that shared lock must use a new owner ID; retries under the lock can use a new generation for the same owner. Foreground DPU preparation is a separate path: it runs before the creation/deletion fence, then attachment and allocation cleanup check the captured machine lifetime and deletion state. Refer to [Foreground Completion and Caller Recovery](#foreground-completion-and-caller-recovery).

`request_cancellation` captures the latest attempt and requests cancellation when it is Pending. Cleanup and terminal states are captured unchanged; Attached returns `NotCurrent` and requires ownership lookup and release. No saved attempt produces a handle recording that absence. The returned `AllocationCleanup` identifies the observed attempt without promising that its conditional write applied. Commit, then call `wait` outside the transaction to finish cleanup through the original provider. A delayed waiter cannot cancel a newer attempt for the same owner and slot. The [cleanup API contract](../../crates/resource-pool/src/cleanup.rs) specifies state checks, immediate errors, and the 30-second wait budget.

Before removing creation IDs, reacquire the creation lock and recheck the consumer's current identity and desire. Check `is_complete` to confirm that the captured attempt is still the latest and has finished cleanup, or that the captured absence remains unchanged. An Attached assignment in another pool may remain retained while a new remote request is prepared. An attachment in the selected pool, any Pending attempt other than the controller's own replay, or unfinished cancellation or release blocks preparation. Unfinished cleanup also blocks controller replay until recovery confirms it. Integrated preparation does not inspect remote request history.

Keep generic conversion at the typed pool boundary. The provider interface handles a closed value enum, so one client supports every pool without a VNI-specific transport. Validate the response against the authoritative configured or persisted pool value kind and the Rust consumer type. The legacy `IpAddr` handles for `lo-ip` and `vpc-dpu-lo` have an `Ipv4` descriptor tag but accept either address family; that tag must not reject a valid IPv6 pool. An `Ipv6Addr` consumer remains IPv6-only. Apply narrower domain checks, such as VNI width or ASN validity, at the consumer boundary.

The v2.4 gate rejects remote selection during configuration resolution. Startup also rejects saved gRPC bindings, even when their pools no longer appear in configuration. Both checks run before the first ordinary seed reconciliation in `setup.rs`, registry construction, or the separate PKey seeding path, preventing provider calls and binding, seed, or growth writes. Administrative growth validates the complete request against the same activation boundary before mutation.

Startup constructs one registry and the clients it owns, then injects shared handles into API services and controllers. A caller does not construct a connection or credential loader for each allocation.

Authoritative startup (`listen_only = false`) defines remote pools from saved seed definitions or resumes their saved registration requests. It preserves the original provider pool ID and revision across retries. Listen-only startup requires an accepted revision and leaves pending definitions unchanged; pending growth does not hide an older accepted revision. Both modes check the provider protocol, identity, and value domain before startup completes. Registration failure aborts startup. `Stats` does not establish readiness.

Authoritative startup starts provider recovery and one cleanup sampler before configured consumers initialize. Startup does not wait for a successful recovery pass. Reconciliation failures are logged, and unfinished work remains available for later rounds; recovery does not create entities. Listen-only startup starts neither task. The API owns cancellation and waits for tasks until its shutdown deadline, then stops any remaining tasks. The production remote-selection gate still applies before registration; tests exercise remote startup below that gate.

### Integrated Preservation

The Integrated backend retains owner strings, partition selection, errors, caller rollback, and conditional-release results. Allocation writes its record in the same SQL statement that reserves the inventory value. Release uses a short transaction on the supplied connection, or a savepoint when the caller already has a transaction; it never commits the caller's surrounding transaction. Integrated work does not acquire remote request or provider identities.

Old Integrated allocations remain valid without acquiring remote handles. Integrated cleanup continues using its existing ownership checks. New remote generations do not retroactively change the same-owner semantics of Integrated exact allocation.

### Shared Allocation Records

Every backend uses one `resource_pool_allocations` record to describe an allocation. `ResourcePoolAllocation` keeps its UUID, logical pool, owner, state, and timestamps. `AllocationSource` holds the details specific to Integrated or remote allocation. The common model and bounded reads live in `api-model::resource_pool::allocation` and `api-db::resource_pool::allocation`.

Integrated records link to their inventory row and store its value, assignment mode, and allocation time. The existing `allocate` and `allocate_exact` helpers insert the record when they reserve a value. `release` frees the value and deletes the record together. It first updates the inventory row, then deletes its record in a separate statement inside the same transaction. That second statement sees the correct record even if release had to wait while another transaction released and reallocated the value to the same owner. A failed record write rolls back the inventory change. Release still succeeds when the matching inventory allocation has no record.

For remote allocation, the record starts before contacting the provider. Its allocation UUID is also the provider request UUID. The record saves the binding, original request, completion authority, and any confirmed result. A timeout leaves that result absent; recovery uses the saved request. Attachment and cleanup update this same record. There is no separate operations table or second lifecycle to synchronize.

Integrated release deletes its record. Remote records remain after confirmed cancellation or release so delayed retries can still be recognized. Active-allocation reads include assigned values that are pending attachment, attached, or awaiting cleanup; they exclude requests without an assignment, rejected requests, and terminal records. Recovery reads can load those retained remote records separately. This records an allocation's current progress, not every event in its history.

The migration copies existing allocated inventory with `INSERT ... SELECT`. Missing historical allocation times or assignment modes remain absent. `created_at` is when NICo inserts the record, including during backfill; `updated_at` is the last applied write. Integrated `allocated_at` preserves the inventory time. A remote provider's allocation time is unknown and is not invented from a local timestamp.

The Rust helpers maintain Integrated records. Older binaries and direct inventory SQL do not maintain them, and supporting those writers is outside this feature's upgrade contract. If such a writer frees an inventory value but leaves its allocation record, allocating that value again fails the record's uniqueness check. Any manual reset must remove the corresponding Integrated records in the same transaction that frees inventory. No triggers or SQL functions mirror those writes. The migration remains additive and can run with an existing instance, but records are maintained only by the incoming code. Adding the inventory foreign key blocks inventory writers until the migration commits; migration duration has not been measured on deployment-sized data.

An allocation-details API and web page can use this common model in a later change. P06 provides the storage and read helpers; it does not add a public inspection API or enable a production remote pool.

## Binding and Authority

Configuration names select a binding; they do not identify the authority that issued an allocation.

The binding contract distinguishes these identities:

| Identity | Meaning |
| --- | --- |
| Backend name | Operator-facing configuration reference |
| Authority ID | Stable provider identity checked against the saved binding; independent of URL and credentials |
| Provider pool ID | Stable identity of the provider's pool within that authority |
| Logical pool name | Existing NICo pool identity used by typed handles |
| Binding identity | Saved UUID for the logical pool and selected backend; the wire `PoolBinding` also names the resolved provider pool |
| Request identity | Allocation UUID used as `request_id` on the wire; unique across all bindings within the issuing authority |
| Eligibility revision | Immutable effective eligibility used by one operation; `eligibility_revision` on the wire |

NICo generates a random UUID when saving a new binding. Allocation callers must generate a fresh random request UUID for each new attempt and reuse the saved UUID on retries across replicas. Deriving request IDs from an owner or slot can collide across deployments sharing a provider. The wire identifiers remain opaque strings; providers compare them exactly without requiring UUID syntax.

An omitted pool `backend` selects Integrated. An unknown reference is an error, never a fallback. A named Integrated backend still uses the caller's database transaction. An omitted `remote_pool` resolves to the logical pool name; an explicit alias only changes provider lookup. Empty names are invalid.

The `resource_pool_binding` row saves the selected backend, expected authority, and configured provider alias before registration. For the first definition, [P08](https://github.com/dsx-ai-factory/infra-controller/issues/7137) resolves that alias with `Describe`, checks the returned authority and value domain against the binding, and saves the resolved provider pool ID in the definition's `PoolBinding`. Later registration attempts reuse that saved identity without resolving the alias again. P07 accepts the already resolved identity; it does not call `Describe`.

Every later RPC uses the saved `PoolBinding`, including after a reconnect; the provider must reject an authority or pool it does not serve. The gRPC client does not issue an extra `Describe` behind each method call. An endpoint or credential update must preserve the saved authority and resolved pool. Provider identity checks supplement authenticated TLS; a self-reported ID alone does not authenticate a service.

Retain issuing authority, provider pool, and binding identity on every remote allocation record. Lookup and release use that record even if configuration changes. Removal or redirection of a binding with unresolved requests, attached reservations, retained allocations, or unfinished cleanup is rejected. Terminal allocation records also keep their binding: the database foreign key prevents deleting it while those records remain.

[P03: named backends and bindings](https://github.com/dsx-ai-factory/infra-controller/issues/7132) owns exact TOML keys beyond the agreed selectors, precedence, credential delivery, and startup validation. It also owns the explicit first-selection procedure for an upgraded deployment and whether a previously seeded, drained binding can be reassigned. Until that procedure is implemented and tested, changing an existing binding is rejected. An empty allocation list alone is insufficient because a request can still be in flight.

Parse selectors separately from the legacy `ResourcePoolDef` seed payload and compare only that payload for definition drift. Keep selectors out of its stored JSON so old binaries continue decoding the snapshot and a selected backend does not cause a false drift warning. Persist binding metadata separately and reconstruct it on every replica, including replicas that do not perform seeding.

Ordinary pool declarations gain optional `backend` and `remote_pool` selectors beside their existing definition fields. PKey selectors belong beside the existing required `pkeys` array under `[ib_fabrics.<fabric>]`; omission selects Integrated and the logical name `ib_fabrics.<fabric>.pkey`. Preserve the fabric configuration and its separate startup path; do not require a duplicate `pools` declaration.

## Effective Eligibility

TOML defines NICo's initial eligibility. The backend determines which eligible values are available and reserves them. This does not make edited TOML a live allocation filter.

For ordinary `pools` declarations, the existing lifecycle remains:

| Operation | Result |
| --- | --- |
| Seed a new pool | Expand its declared values and assignment modes; store the seed definition |
| Restart with the same declaration | Preserve inventory and allocations |
| Edit ranges and restart | Warn about drift; preserve effective inventory and the stored seed snapshot |
| Remove a declaration | Warn; do not implicitly release or delete its values |
| Explicitly grow | Add missing eligible values; preserve ownership and assignment mode of existing entries |

PKey pools are an existing exception: each startup additively applies the fabric's `pkeys` ranges without ordinary snapshot drift handling. Removing values does not shrink the pool. Integrated keeps this behavior. Remote PKey startup adds missing eligibility through the revision growth procedure below before serving allocations; replay reuses the prepared revision. P03 propagates the selectors through this path, P08 implements eligibility growth, and the v2.5 PKey task preserves the consumer lifecycle.

Growth does not rewrite the original seed snapshot. Therefore, effective eligibility cannot be reconstructed from that snapshot alone. Integrated persisted value rows are authoritative for upgrading an existing pool, including values added by growth and their assignment modes.

### Values and Selection

The shared contract preserves these value domains and expansion rules:

| Value Kind | Required Representation and Semantics |
| --- | --- |
| Integer | Signed `i64`; explicit range start included and end excluded |
| IPv4 address | Typed IPv4 address; explicit address ranges exclude the end; prefix expansion includes the network address and excludes broadcast |
| IPv6 address | Typed IPv6 address; explicit address ranges exclude the end; prefix expansion includes all addresses |
| IPv6 delegated prefix | Typed network and prefix length; distinct from a single IPv6 address; preserve existing prefix enumeration |

Wire values use a discriminated value kind, not an unsigned VNI field or a string that every consumer reparses differently. Prefix validation rejects malformed or noncanonical provider values before attachment. Transport encoding must round-trip every supported value without narrowing it.

The [conversion library](https://github.com/dsx-ai-factory/infra-controller/issues/7634) converts accepted TOML declarations to these wire values. IPv4 and IPv6 address prefixes and delegated-prefix parents use their network address, preserving existing expansion. Prefix-range endpoints with host bits remain invalid. The [provider API README](../../crates/resource-pool-api/README.md#definitions-and-growth) gives a concrete normalization example.

Selection is explicit:

| Selection | Eligible Partition | Conflict Semantics |
| --- | --- | --- |
| Automatic | `auto_assign = true` | Select a free eligible value |
| Requested create | `auto_assign = false` | Reserve the requested free value in the manual partition |
| Exact transition | Either partition | Reserve precisely the requested value; no implicit ownership transfer |

Integrated `allocate_exact` still conflicts when the value is already allocated, even to the same owner. Remote idempotency replays one operation; it does not make a different operation by the same owner succeed on an occupied value.

For a new pool, require exactly one of a prefix or nonempty ranges, preserving existing definition validation. Omitted ranges default to empty; explicitly empty ranges have the same meaning. Neither permits unrestricted allocation or import of the provider's whole inventory. Empty ranges without a prefix are invalid. Eligibility follows the accepted declaration and retains assignment mode per value; an existing overlap or growth preserves the mode already established for that value.

### Eligibility Revisions and Growth

[P08](https://github.com/dsx-ai-factory/infra-controller/issues/7137) saves each remote pool's effective definition in `resource_pool_registration`. A record contains the serialized `DefineRequest`, its revision number, and whether the provider has acknowledged it. The definition lists the value kind, eligible intervals or prefixes, and assignment modes, including explicit growth beyond the TOML seed. Each allocation names the revision it uses, and accepted definitions remain available to check older requests after growth.

Registration records one definition revision, rather than a new row for every RPC attempt. `Define` compares the complete immutable request on replay; reusing a revision ID with different fields or declaration order is an error. The wire request does not require a separate content digest. An acknowledged definition does not reserve a value.

The provider acknowledges that it can enforce the eligibility, without claiming that it owns or has provisioned every value in it. Provider API v1 requires all value kinds and selection modes. `Describe` reports whether `Stats` is supported; inventory creation is outside this API.

Explicit growth saves a successor eligibility revision, obtains provider acknowledgement outside a database transaction, then records that acknowledgement locally. Calls already dispatched keep their previous revision. If the `Define` reply is lost, repeat it with the same revision identity. No local success is reported before the acknowledgement is saved.

Growth adds eligibility; it does not move existing values between assignment partitions or promise new provider capacity. Reject unsupported operations and invalid mixed-pool batches before mutations. Multi-authority growth cannot promise a distributed atomic commit; its administrative contract must report recoverable progress or reject that batch before dispatch.

Validate every returned assignment against the operation's accepted eligibility revision and the consumer's domain. Background recovery checks request identity and the bound value domain. Shared [`ResourcePoolWithBackend::prepare_request`](../../crates/resource-pool/src/allocation.rs) loads the request's accepted revision, and [`RemoteResourcePool::allocate`](../../crates/resource-pool/src/remote.rs) validates the recovered value and assignment mode against it. The caller must repeat current entity admission checks in the attachment transaction. P08 supplies the persisted revisions; [P11](https://github.com/dsx-ai-factory/infra-controller/issues/7140) owns VPC caller adoption.

For an unattached attempt, an invalid `Recover` response requests cancellation using the saved operation identity. Block attachment and leave an unchecked provider handle unsaved; cancellation does not need that handle. A `ReleaseRequested` allocation keeps its release intent when recovery returns an invalid response; retry recovery without confirming release. Do not discard the original request identity or repeatedly allocate unconstrained values until one fits.

### Presence, Capacity, and Membership

Remote bindings do not seed synthetic rows into Integrated inventory. Their binding and accepted eligibility records establish configuration presence. Shared startup registration checks the provider's protocol and identity; `Stats` reports capacity and does not establish readiness. Seed reconciliation must branch on the binding before applying the local-row New, Backfill, or Anomaly classification.

The existing gates need explicit backend-aware equivalents:

| Existing Gate | Remote Contract | Owner |
| --- | --- | --- |
| Mandatory pool startup checks | Integrated and unbound pools require free local inventory. A saved remote binding requires an accepted definition; pending growth does not hide an earlier accepted revision. Shared remote registration also checks provider protocol, identity, and value domain. Consumer-specific remote readiness follows with caller adoption | [Shared startup](https://github.com/dsx-ai-factory/infra-controller/issues/8297), P11, v2.5 pool enablement |
| Optional IPv6 allocation and backfill | Integrated needs stored inventory. Remote needs a saved binding and acknowledged definition, including definitions with no eligible values. A configured exhausted pool returns an allocation error | v2.5 loopback enablement |
| ASN backfill | Integrated retains its absent/full inventory gate and batch. Remote attempts use the saved binding and accepted definition; classified slot and provider failures allow later rows, while database and corrupt ownership failures stop the pass. Stats is not an admission gate | [ASN adoption](https://github.com/dsx-ai-factory/infra-controller/issues/8562) |
| VPC routing-profile transition | Shared `has_values` checks destination presence; `find_integer_overlap` compares complete internal/external VNI membership, including manual, allocated, and grown values | [Shared operations](https://github.com/dsx-ai-factory/infra-controller/issues/8901), P12 |
| Metrics, list, and IP finder | Inspect the selected backend or durable assignment records appropriate to the query; preserve unknown and unavailable states | P09, P10 |

The [common-pool constructor](../../crates/api-db/src/resource_pool.rs), [native machine allocation helpers](../../crates/api-db/src/machine.rs), [IPv6 backend preparation and backfill](../../crates/site-explorer/src/dpu_loopback.rs), [ASN backend dispatcher](../../crates/site-explorer/src/dpu_asn.rs), and [VPC transition handler](../../crates/api-core/src/handlers/vpc.rs) contain these gates. Remote overlap checks use full effective eligibility, including any retained assignments, rather than only allocations observed locally. A provider's inventory outside NICo's eligibility does not make those values NICo pool members.

## Stored Allocation and Recovery Records

Reservations persist until explicit release. There are no expiry or renewal semantics in the first provider contract.

The records must satisfy these requirements. [P06: allocation persistence](https://github.com/dsx-ai-factory/infra-controller/issues/7135) supplies one shared allocation table, including remote request and recovery details. P07 and the consumer adoption work add entity attachment and completion intent where each workflow needs them.

| Stored Information | Required Contents |
| --- | --- |
| Binding and definition | The binding saves the logical pool, authority, configured provider alias, and binding UUID; its saved definitions contain the resolved provider pool ID and eligibility revisions |
| Allocation record | UUID, logical pool, owner, lifecycle state, timestamps, and details for its Integrated or remote source |
| Remote request, within its allocation record | The allocation UUID also identifies the provider request; immutable inputs retain the binding, eligibility revision, slot, generation, and completion authority |
| Assignment | Allocation handle, typed value, assignment mode, and associated immutable policy payload; the saved request identifies the issuing authority and provider pool |
| Attachment | Entity and slot reference to the assignment; retained until the entity's lifecycle permits release |
| Terminal remote allocation | Retained request, result, and final state sufficient to recognize replay and diagnose cleanup |

An owner includes its resource type and stable ID. The slot identifies the allocation's purpose within that owner. For a VPC-DPU loopback, the slot includes the VPC identity; `(pool, machine_id)` alone is not unique. A new allocation attempt after terminal cleanup receives a new generation and operation ID.

Persist the operation before any provider call. Its identity and request never change on retries or worker takeover. Uniqueness and conditional transitions permit at most one operation for an owner, slot, and generation, and at most one unresolved unattached attempt for that owner and slot across generations. Retained Attached assignments from earlier generations remain independent. A fresh generation cannot bypass Pending or CancelRequested work. NICo compares the full saved request on replay, including its scope, selection, requested or exact value, eligibility revision, and completion authority. The caller chooses the generation; storage checks uniqueness and unfinished work, not numeric ordering.

Do not use a transaction rollback, an elapsed work lease, or absence of an entity as proof that the provider did nothing.

### Local Lifecycle

Remote allocation records use these states, with transition guards implemented in short database transactions. Integrated records are `Attached` until release deletes them:

| State | Meaning | Permitted Successor |
| --- | --- | --- |
| Pending | Intent committed; dispatch can be absent, running, or have an unknown result | Attached or CancelRequested |
| Attached | Entity and validated assignment committed together | ReleaseRequested after consumer-specific drain or retention checks |
| CancelRequested | Attachment forbidden; provider reservation must be cancelled, including a request not yet received | Cancelled or Released after terminal provider acknowledgement |
| ReleaseRequested | Entity no longer uses the assignment; cleanup retains original handle and issuing authority | Released after provider acknowledgement |
| Cancelled | Provider guarantees this operation cannot reserve later | Terminal |
| Released | Original allocation is gone; replay cannot create another | Terminal |

A provider result can be persisted while the operation remains Pending. Result availability does not grant attachment permission. A definite failure also remains Pending and keeps the owner slot occupied until cancellation is confirmed; saving a failure alone does not permit a new generation. The transaction attaching the entity also moves the allocation record to Attached; it must verify the current completion authority, slot generation, policy, and Pending state.

Cancellation first conditionally moves Pending to CancelRequested. Attachment and cancellation contend on the same durable state, so exactly one can win. If attachment already committed, cancellation must follow the entity's normal deletion or retention lifecycle rather than release its live assignment.

A routing change that retains an inactive VNI must retain that assignment's handle and policy independently of the new active generation. Explicit inactive-VNI cleanup releases only the retained assignment after its existing version and expected-value checks.

The operation record survives a failed entity transaction. Cleanup records survive entity deletion. If a workflow allocates several resources, persist each reservation and an aggregate completion intent. Failure of the second allocation cancels the first unless the entity transaction attached the complete set. P07 defines the coordination, and each consumer adoption owns its entity-specific completion intent; P06 does not introduce a generic workflow engine.

### Work Ownership

Use `WorkLockManager` to coordinate long-running work across replicas. Call `fence_transaction` before protected writes, keep those writes in that short transaction, and retain the work guard until protected work stops.

A lease can expire while its former worker still runs. The provider therefore must make overlapping requests safe independently: repeating allocation for the same operation is idempotent, cancellation is terminal, and release targets one handle. A stale worker cannot attach after losing its database fence or after CancelRequested wins.

Reacquiring a work lease does not generate a new reservation identity. Reconcile the original operation first. Every writer of the operation lifecycle must participate in the same conditional state contract, including handlers, recovery workers, deletion, and administrative repair.

## Provider Protocol

[P04: provider API and conformance](https://github.com/dsx-ai-factory/infra-controller/issues/7133) defines the versioned [provider schema](../../crates/rpc/proto/resource_pool/v1/resource_pool.proto). The [`resource-pool-api` crate](../../crates/resource-pool-api/README.md) generates its client and server separately from Forge reflection, so provider implementations do not need NICo's database dependencies. The wire API uses `Allocate` and `AllocateExact` for allocation and `Define` for eligibility definitions and growth, following the existing pool API. The following table describes their roles in recovery:

| Operation | Contract |
| --- | --- |
| `Describe` | Resolve an alias to stable authority and pool IDs; report the value domain and `supports_stats`. These IDs do not authenticate the provider; the `resource_pool.v1` package identifies the protocol version. |
| `Define` | Acknowledge one immutable eligibility revision, including additive growth. |
| `Allocate` | Allocate an automatic value or the requested manual value; success includes required provider provisioning. |
| `AllocateExact` | Allocate the requested value from either assignment partition without changing its mode. |
| `Recover` | Return `unknown`, `pending`, `allocated`, `cancelled`, `released`, or `failed` for the original operation. |
| `Cancel` | Prohibit this operation from creating or retaining a reservation, even when its allocation request has not arrived. |
| `Lookup` | Read one active assignment and its original operation; a missing, released, or cancelled handle returns `NotFound`. |
| `Release` | Conditionally release the exact issuing identity, handle, owner, slot, and generation; an old release cannot free a later allocation. |
| `Stats` | Report the six used/free counts within an eligibility revision; unsupported statistics return `Unimplemented`, unavailable statistics return `Unavailable`. |

Every RPC has a dedicated request and response message, such as `AllocateRequest` and `AllocateResponse`. Shared payloads sit inside those responses: `allocation` for allocation and lookup, `stats` for statistics. `DefineResponse` is empty. `PoolBinding` names the logical NICo pool and its provider backing; `OperationIdentity` adds the request ID. `Recover` and `Cancel` accept that identity in `operation_identity` and return the same identity alongside `operation_status`, including when recovery reports `unknown`.

Within an authority, a request ID identifies one allocation attempt across all bindings. The provider compares the saved operation on replay, so reusing that ID with a different binding or other changed inputs returns `AlreadyExists`.

Provider operations must be linearizable per operation identity. `Cancel` and allocation share the same durable serialization point. When `Cancel` arrives first, a later `Allocate` or `AllocateExact` observes its terminal tombstone. When allocation wins first, `Cancel` removes that reservation and its exclusively owned provisioning before acknowledging terminal cancellation.

`Cancel` can return `pending` while the provider continues cleanup for the same request. Core keeps `CancelRequested` and repeats `Cancel` with the original identity. When the reply is `pending`, Core checks `Recover` for completed cleanup. It stops after `cancelled` or `released`. A `pending` recovery reply does not distinguish allocation still running from cancellation already accepted, so repeating `Cancel` makes both cases safe. The provider must continue accepted cleanup even without another call. A lost `Cancel` or `Release` reply is ambiguous; Core keeps the saved cleanup intent and repeats the same conditional operation.

The provider's `pending` state means allocation or cleanup is still running. Core's `Pending` state means it has saved the intent but has not attached the assignment or entered cancellation. An `allocated` provider response can therefore still correspond to a `Pending` Core record.

Allocation replay returns the original ready assignment. After cancellation or release, both allocation RPCs return `FailedPrecondition`; `Recover` returns `cancelled` or `released`. Definite allocation failures remain available as `failed` and replay the same error until `Cancel` marks the attempt `cancelled`. A successful `Release` also makes the original allocation request terminal, preventing a delayed replay from recreating it.

### Retention and Reuse

Version 1 keeps terminal tombstones for the lifetime of the issuing authority. There is no time-based tombstone eviction, Forget operation, or request ID reuse within that authority. This deliberately avoids relying on an unproved maximum network delay or retry horizon.

The provider can compact terminal records to the complete binding and operation identity, immutable request digest, and terminal state, provided it still rejects conflicting requests and cannot recreate work. A failed result retains its error code and message; an active allocation retains its complete assignment. Core retains the corresponding terminal identity and audit linkage. Bound active work and page terminal history; do not load all historical operations into memory.

A future retirement protocol can permit garbage collection only after blocking old requests to the issuing authority, including requests from restored clients using old credentials. Provider disaster recovery must preserve reservation and tombstone durability or stop allocation until reconciliation establishes it.

Ordinary process restart uses the current database. Restoring an older database requires a separate offline recovery procedure. P06 preserves the operation identities, and [P07: execution and recovery](https://github.com/dsx-ai-factory/infra-controller/issues/7136) resumes work against that current database. [P11: Exercise VPC allocation through the remote backend coordinator](https://github.com/dsx-ai-factory/infra-controller/issues/7140) must save the selected binding and allocation request before dispatch. The v2.5 P25 activation task owns the offline restore procedure and its end-to-end proof; activation remains blocked until that work is complete. Stop and fence every original writer, invalidate its provider access, and establish that accepted in-flight requests can no longer change the reconciled state. A provider that cannot establish that boundary keeps the deployment offline. Starting a live clone with the original binding and request IDs and credentials is unsupported; database-local IDs cannot distinguish that clone from a legitimate replica.

Before resuming provider dispatch, entity use, or DPU configuration publication, reconcile all Pending, Attached, retained, and cleanup records with their original provider identities. Matching handles can resume; missing, released, reissued, or conflicting handles quarantine their consumers until repaired and drained as needed. Never render a stale Attached VNI merely because the backup contains it. Provider reservations absent from the backup require an authoritative ownership audit before adoption or cleanup; absence from restored Core state is not cancellation authority. P25 must prove this fence and reconciliation procedure against the integrated Core/REST consumers before enabling remote pools.

A clone used as a new deployment needs new bindings and request IDs and may not replay or claim the original deployment's operations or handles. The library provides no automatic ID rotation or restore mechanism; existing records keep their original identities for recovery.

Handles identify allocation instances, not values. If value 101 is released and reissued under a new handle, releasing the old handle is an idempotent terminal result or an explicit ownership conflict. It must never release the new reservation, even if the owner string is identical.

### Outcomes and Retry Policy

Keep exhaustion, exact conflict, invalid policy or value, request-identity conflict, authentication failure, unsupported capability, unavailable service, and unknown outcome distinct. Preserve diagnostic sources internally and map stable semantic errors at public boundaries.

A timeout leaves the allocation result unknown; it does not mean the pool is exhausted. `Recover` returning `unknown` is only an observation: an earlier allocation request can still arrive. A `cancelled` or `released` response to `Cancel` or `Recover` confirms that the operation cannot retain or recreate a reservation.

Do not fall back to Integrated when a remote authority is unavailable. Retry only the same immutable operation after an ambiguous outcome. Invalid requests, authentication failures, and capability mismatches require correction rather than blind allocation retries.

[P05: bounded gRPC calls](https://github.com/dsx-ai-factory/infra-controller/issues/7134) owns verified TLS, credential refresh, connection reuse, bounded admission, whole-call deadlines, and cancellation. Each client method makes one attempt: excess calls return `Busy`, and admitted calls share one deadline for credential refresh, connecting, and the complete response. [P07: recovery](https://github.com/dsx-ai-factory/infra-controller/issues/7136) supplies library code for retries with the original saved identity, bounded reconciliation, and the `carbide_resource_pool_cleanup_pending` gauge. The [shared startup integration](https://github.com/dsx-ai-factory/infra-controller/issues/8297) starts the coordinator and sampler tasks on replicas with `listen_only = false`. The integration test observes the sampler through the running API. These deadlines bound individual work; they do not expire allocations or tombstones.

`carbide_resource_pool_cleanup_pending` counts all saved `CancelRequested` and `ReleaseRequested` allocations in the database. It samples every five seconds, independently of provider calls, and emits no value before the first successful query. Failed queries preserve the last count. The sampler adds only the `fresh` label: `fresh="true"` while the sample is less than 30 seconds old, then `fresh="false"` until another query succeeds. The count is not split by provider or pool. A provider reply alone does not remove an allocation from the count; Core must save terminal confirmation.

## Foreground Completion and Caller Recovery

A successful create response requires a validated, usable provider assignment and a committed entity attachment. Provider-owned provisioning must be ready before `Allocate` or `AllocateExact` succeeds. This does not require every DPU to acknowledge its later network configuration.

For an API request creating a new Core entity, only the active foreground create attempt can attach it. Persist its completion authority and an attachment deadline before dispatch. The attachment transaction verifies that authority and deadline using database time, then repeats the entity's tenant, authorization, security-group, routing, and overlap checks against current state. Persisted intent does not bypass admission. Foreground failure or cancellation requests CancelRequested; process death eventually expires the attachment authority. A recovery worker can recover and cancel the reservation, but cannot create a previously absent entity from an allocator operation alone.

For a controller adding a slot to an existing entity, a persisted desired generation can authorize recovery to complete that slot. Revalidate the entity, desired generation, and deletion state under the attachment transaction. A removed or replaced desire requires cancellation. This authority must be explicit; it cannot be inferred from the existence of a Pending operation. ASN and IPv6 startup backfill instead use foreground authority and a captured machine lifetime. Allocator recovery cannot finish those attachments.

Apply those authority rules to every allocation caller:

| Caller | Completion Authority |
| --- | --- |
| API create or VPC routing-profile mutation | Active foreground attempt with deadline; mutation also fences the existing entity version and selected pool |
| Configured initial VPC creation | Active foreground attempt with deadline; recheck the configured name under a transaction lock before attachment, and skip names already committed |
| DPU IPv4, IPv6, and ASN discovery or Site Explorer creation | Active foreground attempt. Bound admission while holding a new provider assignment, recheck the captured machine lifetime and deletion state, attach after interface creation in the same transaction as the machine writes, and cancel abandoned preparation |
| ASN startup backfill | Remote uses an active foreground attempt with deadline; revalidate the captured machine lifetime and deletion state, and cancel unused attempts before another generation. Integrated retains its native batch and assignment savepoints |
| IPv6 backfill | Active foreground attempt with deadline. Revalidate the captured machine lifetime, configuration version, and deletion state. Recovery cancels expired, unattached remote attempts. A later backfill or discovery can try again after cleanup |
| VPC-DPU loopback | The active `GetManagedHostNetworkConfig` request can attach the provider address for its DPU and VPC until the foreground deadline. |

DPU IPv4, IPv6, and ASN discovery and Site Explorer creation use foreground preparation through `PreparedDpuLoopback` and `PreparedDpuAsn`. Both Integrated and remote assignments attach after the interfaces exist, within the machine transaction. These callers save no separate creation desire for allocator recovery to finish after a restart. A later discovery attempt rechecks the machine and its attached allocation. An earlier unattached remote attempt must finish cancellation before the same slot can be allocated again. IPv6 backfill follows the same foreground rule. Unfinished remote attempts may need cleanup before another backfill or discovery attempt, while completed allocations survive restart. Ordinary existing-host Site Explorer reconciliation restores IPv4 and remote ASN ownership. Discovery and IPv6 backfill restore saved IPv6 ownership. ASN creation and startup backfill can allocate a fresh value; ordinary existing-DPU ASN repair only restores saved remote ownership. Configured VPC startup likewise starts a new foreground attempt for each missing name. Allocator recovery cleans up abandoned foreground attempts.

DPU hardware IDs can identify a replacement machine after force deletion. Preparation captures the machine creation time, or retained state-history identity when the machine is absent. IPv4 attachment rechecks that identity and the network-configuration version. ASN attachment checks the captured lifetime, then conditionally fills a missing ASN on that live, non-deleting machine; a losing conditional write skips attachment. Force-delete cleanup locks the captured interfaces and machine rows before checking allocation ownership. For discovery reservations, it skips obsolete machine lifetimes and requests cancellation of an unattached reservation or release of an attached allocation. Unattached VPC-DPU loopbacks follow the foreground recovery rule below. Delayed cleanup cannot use an old machine snapshot to release a replacement machine's allocation.

When VPC loopbacks are enabled, a network configuration poll reuses the saved address for each DPU and VPC it renders. Integrated allocates a missing address in the transaction that saves the association. With a provider, the [Core renderer](../../crates/api-core/src/vpc_dpu_loopback.rs) requests one missing address at a time outside the render transaction, starting with the lowest VPC ID. The foreground attempt captures the DPU lifetime under the first preparation lock. It reloads the configuration on that lifetime before attaching the grant and saving the association together. A poll that needs no provider work keeps the existing caller deadline and transaction settings.

The first render runs to completion under the caller’s deadline. If it needs a provider address, preparation and later renders use the time left in a 30-second budget measured from handler entry. Recording cancellation has its own bounded five-second database wait after the work deadline. An already sent statement or commit can finish, and an immediately ready response can win the timeout poll, so the work deadline does not promise that no association commits at or after that instant. A later poll reuses each committed pair even when the earlier response timed out or failed during post-commit Vault or Astra work.

The single-DPU network-config proxy has a 40-second on-site activity deadline, including admission and transport, within a 45-second workflow timeout. The host DPU-list activity shares its 40 seconds across several serial GETs. Either activity can time out before receiving a Core response.

When `fnn.admin_vpc.enabled` is true and VPC loopbacks are enabled, count one Admin pair per participating DPU, including those on hosts without an Instance. Tenant and active service interfaces on the same DPU share a pair when they select the same VPC; active service membership can retain it after host membership ends. A new provider IPv6 grant must be publishable by a rendered interface. If Admin has no complete IPv6 configuration and no tenant or service port on that pair uses the value, Core reports `FailedPrecondition` and cancels that request instead of attaching an invisible grant. Existing Integrated and saved-address projection remains unchanged. Supported provider address-family/device combinations, aggregate REST timing, contention rates, and remote failure metrics require qualification before [activation](https://github.com/dsx-ai-factory/infra-controller/issues/8566).

During force deletion, a DPU may still owe an acknowledgement for its host's Admin configuration. With explicit permission to orphan DPF resources, that configuration can still include a live service port on a secondary DPU. Core can attach the loopback for that port. Final force-delete cleanup releases it along with the DPU's other VPC loopbacks.

If another poll already has a pending request for the same pair, or cancellation/release is unfinished, the competing poll can return `FailedPrecondition`. If the DPU has been deleted by the time Core takes a render lock, the GET returns `NotFound`. A live DPU with a busy or changed host link or Instance returns `FailedPrecondition`, so callers can retry. Core reports the interruption it observes before cleanup. A deadline returns `DeadlineExceeded` and shutdown returns `Cancelled`. If both are ready when polled, preparation checks shutdown first. An in-progress reload checks its timed render first, so it can report the elapsed deadline. If the configuration changes or the render fails, Core requests cancellation of any unused grant by its original request ID. If an outer admission timeout or client disconnect drops the entire handler, immediate cancellation can be skipped; recovery cancels the unattached request after its separate 60-second attachment deadline. Pending VPC-loopback attempts follow this recovery rule even if force cleanup has removed their machine. A later poll can request a new address once cleanup finishes. The [rendering lock order](../../crates/api-db/LOCK_ORDERING.md#vpc-dpu-loopback-rendering) describes what Core rechecks before attachment.

A handler can commit just before its connection disappears. Cancellation that loses to Attached must preserve the entity and assignment. Return ambiguity to the caller where possible, and reconcile by stable entity identity. A lost reply cannot undo a committed transaction.

A public caller-supplied retry key remains optional. Server-generated operation IDs protect internal retries and recovery without changing existing request fields. Two unkeyed POST requests are distinct requests; matching payloads do not prove they represent one intent. A new request for an entity ID and slot with an unresolved unattached attempt returns a `FAILED_PRECONDITION` conflict without dispatch. It does not take over the earlier foreground authority. Internal recovery uses the original operation; the caller can start a new attempt only after terminal cancellation, or reconcile the already committed entity using existing create-conflict semantics.

### REST Ownership

The v2.5 caller-recovery task, P13, saves each VPC creation request and its Core entity ID in a Pending row before dispatch. The row retains the tenant, metadata, request attribution, and requested configuration through a lost reply. If the request omits an ID, the handler generates and saves one before making the Core call.

Successful REST VPC creation requires both Core attachment and local completion. The synchronous result or matching Core inventory completes the saved REST record. Missing inventory does not prove that creation failed. Pending DELETE calls `CancelVpcCreation`: Core returns an already committed VPC or confirms cancellation and allocation cleanup. REST does not reconstruct Temporal event history or redispatch an uncertain create.

Inventory identifies Pending candidates, then reads those VPCs from Core in one bounded batch before completing their REST rows. An absent, mismatched, or unreadable current result leaves the request Pending for a later pass. This read happens outside the completion transaction. Completion matches the saved Site and VPC ID, tenant, metadata, and persisted creation configuration. Those matches establish which Core entity REST will represent, but do not prove which request originally created it. An identical pre-existing Core VPC can complete the Pending row from inventory even if this create returned `AlreadyExists`. This is the field-matching behavior of [CompleteCreation](../../rest-api/db/pkg/db/model/vpc_creation.go), not request-specific ownership proof. Callers that need a new VPC should omit the ID or supply an unused one. Request-specific ownership and automatic collision repair remain separate follow-up design work under the [VPC caller-recovery scope](https://github.com/dsx-ai-factory/infra-controller/issues/8556).

An explicit VPC ID can collide with a Core VPC that REST has not imported. If the tenant or saved creation fields differ, REST keeps its Pending row and dependencies. Neither inventory nor DELETE adopts or removes that conflicting Core VPC. This case requires operator repair under the [VPC caller-recovery scope](https://github.com/dsx-ai-factory/infra-controller/issues/8556):

1. Identify the REST request by its Site, tenant, and VPC ID. Compare its saved inputs with the Core VPC and the creation records. A mismatch alone does not distinguish a pre-existing VPC from one this request created and someone later changed.
2. Establish which request created the Core VPC before changing either record. If that cannot be established, retain both records and their dependencies. Do not mark the REST request rejected simply because creation returned `AlreadyExists` or cancellation returned `FailedPrecondition`.
3. For a confirmed collision with an unrelated Core VPC, stop the affected request's writers before repairing its REST record. Remove only the failed REST request through a reviewed database repair, preserving the Core VPC, its allocations, and any shared DPS group. Verify exclusive ownership before cleaning up a request's DPS dependency. There is no public API that bypasses the identity checks for this repair.
4. Verify that the unrelated Core VPC and its allocation are unchanged. Submit any replacement creation with a new ID, or omit the ID so REST generates one.

Automatic collision recovery is separate follow-up work. It needs a positive identification of the failed request, not a broader interpretation of an error code. There is no general-purpose repair SQL script because the evidence and dependency ownership differ by incident.

Core saves the VPC ID and tenant in `vpc_creation_requests` while creation is unfinished. Initial tenant and security-group admission retains the site's database wait policy. After admission commits, creation checks the ID again under an ID-specific lock. Remote creation saves its request with a five-second limit per database statement before provider work. Integrated creation records its request in the entity transaction, so an allocation or VPC write failure rolls it back. Attachment takes the same lock and rechecks cancellation before inserting the VPC. Successful creation removes the request in that transaction. Cancellation retains the ID and tenant with `cancelled = true`, including when creation has not reached Core. A delayed create then fails before provider work. Provider cleanup runs after the cancellation transaction commits; errors leave the saved decision available for another cancellation call. A cancellation reply distinguishes the committed VPC from confirmed cleanup; a missing result is inconclusive.

The cancellation guarantee requires every participating Core creation writer, REST handler, and inventory worker to honor this contract. Finish deploying those components and drain earlier in-flight creates before relying on Pending DELETE cleanup. The additive schema migration can run with the outgoing binary, but that alone does not make overlapping old and new creation behavior safe. Site retirement is a separate cleanup path and does not settle each Pending creation. Resolve outstanding VPC requests before retiring a Site; automated retirement draining remains an activation qualification item under [P25](https://github.com/dsx-ai-factory/infra-controller/issues/8566).

The [REST VPC handler](../../rest-api/api/pkg/api/handler/vpc.go) commits the Pending row before starting the Core workflow. The [site create workflow](../../rest-api/site-workflow/pkg/workflow/vpc.go) disables automatic create retries. The handler and [inventory activity](../../rest-api/workflow/pkg/activity/vpc/vpc.go) use [CompleteCreation](../../rest-api/db/pkg/db/model/vpc_creation.go) to save the result and status history in a separate short transaction. No cloud database transaction spans the Core call.

VPC and subnet inventory reconstruction is not sufficient request recovery. Other inventory paths can skip unknown entities, and request metadata is not necessarily recoverable from inventory. The owning Core operation must distinguish unfinished work from confirmed cancellation before REST abandons its dependencies.

For an IPAM-managed IPv4 subnet, REST commits the Pending subnet, its Site-facing VPC and segment IDs, and the exact prefix grant before dispatching Core creation. A lost reply leaves the grant with that row. Inventory refreshes the original ID from Core and applies the reported state only when the segment is a Tenant segment in the saved VPC with exactly the claimed prefix. If REST has never observed the segment, missing inventory leaves the subnet Pending and its grant held, including after restart. To abandon it, explicitly DELETE the original REST subnet.

A successful `CancelNetworkSegmentCreation` permanently reserves the segment UUID against later creation. If the segment is absent, Core records the original VPC and prefix with the reserved ID and confirms cancellation. If the matching segment exists, Core reserves the ID and returns that segment, including while it drains. REST returns the prefix once Core confirms cancellation or removal and no REST instance interfaces reference the subnet. A conflicting identity or an inconclusive settlement keeps the grant held. The [upgrade guide](../../docs/manuals/upgrade.md#upgrades-that-introduce-ipv4-subnet-claim-retention) describes when claim retention takes effect.

The [REST workflow bounds](../../rest-api/common/pkg/util/workflow.go) are 40 seconds for an activity and 45 seconds for workflow execution. VPC creation and deletion share a 50-second main-operation budget across prerequisites, Site calls, and local completion. This is not a hard HTTP response limit. Ordinary deletion can wait another five seconds for workflow termination after timeout. Rejected-creation deletion gives DPS cleanup a separate five-second deadline after local deletion. A Pending DELETE that discovers a committed VPC uses the remaining budget for ordinary deletion. Both DELETE Site calls share a deadline two seconds before the main-operation deadline, leaving time to commit the confirmed result locally. Earlier caller deadlines still cap the whole operation. Fit provider attempts, any caller wait or backoff, local attachment, and response handling inside the remaining activity budget. P05 bounds one attempt to 10 seconds, including at most 5 seconds for connection setup, and returns `Busy` immediately when all 32 call slots are occupied. Recovery does not keep a timed-out HTTP request alive or introduce a new REST status. Pending means REST has not confirmed the creation result, even when Core may already have committed the VPC. Provisioning follows a confirmed Core result without an active VNI.

## VNI and Route Target Assignment

A VPC reservation returns one immutable assignment containing its VNI and optional route target (RT) policy. `Recover` returns the same pair. Persist and attach them together; a later lookup must not silently replace policy for an existing reservation.

The generic value remains an integer. RT policy is associated assignment metadata, not another integer pool or a globally unique allocation. Shared RTs are valid. Non-VPC consumers reject unexpected VPC policy metadata.

### Presence and Generated Policy

Preserve existing per-VPC override precedence: an omitted direction inherits its named-profile list, while a present empty override suppresses that inherited list.

Use an optional policy message with independently present import and export collections. A present collection can be empty; a repeated field alone cannot preserve that distinction. Keep presence through protobuf, Rust, persistence, and DPU configuration.

The composition rules are:

| Provider Policy | Generated RTs | Configured Profile and Site RTs | Provider Lists |
| --- | --- | --- | --- |
| Absent | Preserve existing behavior | Preserve existing resolution | No addition |
| Present, preserve mode | Preserve existing behavior | Preserve existing resolution | Add each present list; an empty list adds nothing |
| Present, replace mode with explicit operator opt-in | Suppress generated own import and export RTs, including automatic template generation | Preserve explicitly configured profile and site additions | Both lists required; an empty list deliberately contributes none |

Omitted mode means preserve. Replace without the operator's explicit opt-in is an error. An absent direction in preserve mode leaves that direction unchanged; an absent direction in replace mode is invalid. Explicit empty replacement does not erase separately configured site or profile policy. The effective own import and export sets must share at least one RT so DPUs in the same VPC can exchange routes. Empty provider lists are valid when configured policy supplies that common RT; otherwise reject replacement during admission.

Do not interpret the mere presence of provider RTs as replacement. A separate future policy update cannot mutate an active reservation implicitly; it needs an explicit versioned entity operation and the same admission checks.

### Peering and Admission

Resolve effective own and peer routing policy once in Core and use that result for tenant prefix-overlap admission and DPU configuration. Do not independently reconstruct a peer's import identity from its VNI when the peer replaces generated RTs.

The provider must identify which export RTs safely identify this VPC for explicit peering. Require those peer identity RTs to be a subset of the VPC's effective exports, reserved for that VPC within the routing domain. Importing every shared export tag could accidentally connect unrelated VPCs. If a replaced VPC lacks a safe peer identity, reject a peering operation that needs it. Ordinary shared policy RTs remain valid for intentional shared routing.

The [FNN template](../../crates/agent/templates/nvue_startup_fnn.conf), [peer VNI construction](../../crates/api-core/src/ethernet_virtualization.rs), and [prefix-overlap admission](../../crates/api-core/src/handlers/tenant_prefix_overlap.rs) are the existing consumers to align.

Replacement suppresses both the explicit `<ASN>:<VNI>` emission and any `auto` entry that would recreate the removed routing membership. Preserve the existing renderer output when policy is absent. P14 and P15 own central resolution, wire presence, own/peer rendering, and device qualification.

An older DPU can ignore newly added protobuf fields. Require an explicit capability and placement check before accepting replacement or placing that VPC on a DPU. Unknown capability is unsupported. This admission requirement does not add an all-DPU acknowledgement barrier to create success.

## Failure and Recovery Table

These cases are required conformance and production-path proofs. Local transaction fences and provider terminal states have separate responsibilities:

| Failure or Interleaving | Required Recovery | Forbidden Outcome |
| --- | --- | --- |
| Crash after intent commit, before dispatch | Recover same ID; cancel if foreground authority expired | New reservation ID solely because of restart |
| Provider commits, reply is lost | Recover original assignment or cancel same operation | Duplicate allocation or provisioning |
| `Recover` says `unknown`, delayed allocation arrives | `Cancel` establishes a tombstone before local cleanup is terminal | Treat `unknown` as proof of no future reservation |
| `Cancel` arrives before allocation | `Allocate` or `AllocateExact` returns `FailedPrecondition`; `Recover` reports `cancelled` | Late reservation after cleanup |
| Allocation arrives before `Cancel` | `Cancel` cleans the original reservation before terminal acknowledgement | Acknowledged cancellation with live provisioning |
| Provider returns an invalid value or policy | Keep the original request identity, prevent attachment, and cancel without saving an unchecked handle | Forgetting an allocated resource because validation failed |
| Local attachment fails or rolls back | Operation remains recoverable; active foreground can retry, otherwise cancel | Lost remote allocation identity |
| Attach races with cancellation | One local Pending transition wins; Attached follows entity lifecycle | Cleanup releasing an attached allocation |
| Work lease expires and another worker takes over | Same operation ID; stale database fence fails | Stale worker attaching or generating another reservation |
| Entity deletion commits, release reply is lost | Retain ReleaseRequested and original handle; retry | Lost cleanup after row deletion |
| Old release follows value reuse | Release only original handle and generation | Releasing the new holder of that value |
| Released allocation request is replayed | Allocation returns `FailedPrecondition`; `Recover` reports `released` | Recreating a reservation after deletion |
| Core commits, client loses reply | Preserve attachment; reconcile durable caller identity | Releasing a live reservation based on client timeout |
| Foreground disappears before attachment | Expire completion authority and cancel | Background creation of an unrequested new entity |
| One of several required allocations fails | Cancel unattached reservations by original identities | Partial entity success or leaked first reservation |
| REST rolls back after Core commits | Reconcile local entity and retain dependent IPAM hold | Reuse of a prefix still attached in Core |

## Compatibility and Activation

Production startup rejects remote selection before provider calls. Clients and providers must adopt the binding and request identity contract together before remote activation. Removed protobuf field numbers and names remain reserved, but this does not make a provider that requires a site ID compatible with the updated API.

Integrated deployments retain their configuration, inventory values, owner checks, caller rollback, generated RTs, API fields, and metric contracts. The allocation-record schema is additive. Older binaries do not maintain these records; a release by an older binary can leave a record that prevents later reallocation. Running or rolling back to those binaries after this migration requires separate record repair and is outside this feature's supported upgrade path. No compatibility triggers or catch-up process are included.

Before remote activation, every participating API, controller, and startup writer must understand binding and operation records. An old writer that ignores a remote binding can allocate Integrated values incorrectly. Therefore remote activation requires excluding incompatible writers, not merely deploying one new replica. P03 must implement and test the deployment admission boundary; a failed check leaves selection unavailable.

After remote activation, rollback is supported only to a binary that understands the active binding, recovery, and policy schema. Returning to an older Integrated-only binary requires a separately verified drain and configuration rollback procedure. Do not claim that additive protobuf or schema changes alone make remote downgrade safe.

[P11: Exercise VPC allocation through the remote backend coordinator](https://github.com/dsx-ai-factory/infra-controller/issues/7140) owns VPC caller adoption and remote-service tests below the v2.4 startup gate. There is no operator-facing bypass. The v2.5 P25 activation task remains blocked until allocation, lookup, recovery, retained ownership, and cleanup work for every pool and caller, plus RT and deployment qualification and [recovery for invalid saved definitions](#status-and-scope).

Pool statistics distinguish known capacity, unsupported capacity, unavailable provider, and stale observation. P09 and P10 track observation age in Core's statistics collection and inspection; `PoolStats` reports one observation without a wire timestamp. Do not encode unknown as zero. Integrated metric names and meaning remain unchanged. Legacy numeric-only inspection must return an explicit unsupported or unavailable result when it cannot represent a remote answer; new status-aware fields can report partial information deliberately.

## Verification and Implementation Handoff

P01 uses disposable probes to check the Rust dependency/borrowing boundary and the protocol's race assumptions. They are design evidence, not a production recovery implementation or proof of real provider durability.

The minimum evidence and later implementation owners are:

| Proof | P01 Boundary | Implementation Follow-Up |
| --- | --- | --- |
| Integrated call through shared service | Compile actual model, allocator, and transaction types without `api-core`; caller retains commit | [P02](https://github.com/dsx-ai-factory/infra-controller/issues/7131) proves the library association and borrowed transaction; [P27](https://github.com/dsx-ai-factory/infra-controller/issues/7180) proves production VPC selection and entity rollback after P03 |
| Delayed allocation after `unknown` and `Cancel` | Exercise both provider orderings and retained tombstone | [P04](https://github.com/dsx-ai-factory/infra-controller/issues/7133) supplies reusable checks and a local provider; P05 proves delayed allocation and lost replies over local gRPC, including concurrent allocation/cancellation in [`terminal_cancel_prevents_an_allocation_already_in_flight`](../../crates/resource-pool/src/grpc/tests.rs); P07 adds PostgreSQL recovery and simulated provisioning through `pending` cleanup. P25 must qualify real provider provisioning, durability, and offline restore before remote activation |
| Attachment versus cancellation | Assert Attached with an entity when attachment wins, and CancelRequested without an entity when cancellation wins | [P06](https://github.com/dsx-ai-factory/infra-controller/issues/7135) proves SQL races and persistence |
| Stale release after reuse | Preserve the new allocation under an old handle | [P07](https://github.com/dsx-ai-factory/infra-controller/issues/7136) proves restart and lost replies |
| All-pool policy and compatibility | Trace existing seed, growth, typed values, and consumers | [P08](https://github.com/dsx-ai-factory/infra-controller/issues/7137) proves predecessor-data reconstruction |
| Synchronous caller completion | Trace VPC and REST ownership boundaries | P11 and v2.5 P12, P13, and P26 prove real cross-service failures |
| Effective RT policy | Identify default emission, peer imports, and admission | v2.5 P14 and P15 prove rendered output, old-DPU rejection, and device behavior |

Later PRs must inventory retained tests before adding cases. Put each proof at the narrowest layer that exercises its distinct failure boundary. An in-memory protocol probe does not substitute for SQL fencing, restart persistence, caller rollback, or a real gRPC provider.

[P02](https://github.com/dsx-ai-factory/infra-controller/issues/7131) establishes the standalone library. P03, P04, and P06 implement configuration, protocol, and persistence against this contract. [P27](https://github.com/dsx-ai-factory/infra-controller/issues/7180) then routes Integrated VPC allocation and release through P03's resolved per-pool dependencies. The [shared operations prerequisite](https://github.com/dsx-ai-factory/infra-controller/issues/8297) supplies the allocation interface and API startup lifecycle. P11 adopts them in API VPC creation and deletion for the gated Remote integration; [configured VPC creation](https://github.com/dsx-ai-factory/infra-controller/issues/8432) uses the same operations with per-VPC commits. Revisit estimates after the P07 and P11 production-path proofs, before parallel consumer work depends on untested assumptions.

The v2.5 task identifiers used here are planning identifiers, not GitHub issue numbers:

| Plan ID | Required Consumer Work |
| --- | --- |
| P12 | Complete VPC VNI lifecycle, retained assignments, and admission |
| P13 | Core and REST create identity, lost-reply recovery, and synchronous completion |
| P14 | Central effective RT resolution with unchanged Integrated behavior |
| P15 | Provider RT replacement, peer imports, DPU compatibility, and device qualification |
| [P21](https://github.com/dsx-ai-factory/infra-controller/issues/7141) | Allocate missing VPC-DPU loopbacks during network rendering and release them when their associations are removed. Includes the preparation work originally planned as P20. |
| P25 | Establish safe recovery for invalid saved definitions, qualify real provider provisioning and durability, and prove offline restore fencing and reconciliation before enabling remote pools |
| P26 | Keep the original REST subnet and IPAM grant across uncertain creation, then reconcile the matching Core segment or settle its ID on explicit deletion |

These tasks belong to the later enablement epic; the published v2.4 epic does not claim customer-ready remote allocation.
