# NICo Flow <Badge intent="info">v2.2</Badge>

Flow provides rack inventory and durable orchestration for power control, firmware updates, ingestion, and bring-up. It groups component targets by rack so each rack has its own task and execution status.

## Service boundaries

Flow accepts gRPC requests, resolves inventory and operation rules, persists tasks in PostgreSQL, and runs tasks through Temporal. Its component managers call NICo Core for hardware operations. Core selects the backend that performs those operations, including RMS where configured.

```mermaid
flowchart TD
    Client[Flow gRPC client] --> Flow[Flow service]
    Flow --> DB[(Flow PostgreSQL)]
    Flow --> Temporal[Temporal workflows]
    Temporal --> Manager[Flow component managers]
    Manager --> Core[NICo Core]
    Core --> Backend[Configured hardware backend]
```

[Flow component-manager configuration](../configuration/flow-component-manager.md) selects Flow implementations and providers. [Core RMS configuration](../configuration/rms.md) controls the downstream Core layer.

## Inventory and execution

| Concept | Responsibility |
| --- | --- |
| Rack and component | Identify hardware and its rack membership. |
| NVLink domain | Group racks into a logical domain. |
| Task | Track one rack's operation and Temporal execution. |
| Operation rule | Define ordered stages, component steps, actions, and verification. |
| Task schedule | Persist an operation and rack scope for recurring or one-time dispatch. |
| Operation run | Freeze selected rack targets and execute a firmware rollout in phases. |

The task manager resolves a request into rack tasks. The resolved operation rule is included in workflow input. Temporal runs rule stages in order and steps within a stage in parallel; component-manager activities perform the external calls. A failed stage stops the task without rolling back earlier hardware actions.

Task schedules and operation runs persist their own orchestration state in Flow's database. Their dispatchers submit tasks to the task manager. The internal job scheduler also runs service jobs such as inventory synchronization; it is separate from user-defined task schedules.

See [Flow Operations](../operations/flow/overview.md) for operator workflows and the [implementation reference](../development/flow/flow-internals.md) for package and storage details.

## Persisted firmware authentication

| Variable | Description | Default |
|----------|-------------|---------|
| `FLOW_DATA_ENCRYPTION_KEY_PATH` | Path to the base64-encoded 32-byte key used to protect persisted sensitive Flow data | Unset; the Helm chart mounts a key automatically |

Flow encrypts firmware download authentication data before task, schedule,
operation-run, or Temporal persistence. Device login overrides on tray firmware
tasks use the same key and a separate authenticated purpose. Device overrides
are unsupported in schedule and operation-run templates. Ciphertext envelope version 1 records the encryption
key's non-secret SHA-256 fingerprint so a mismatched key fails explicitly. The
AES-GCM additional authenticated data provides firmware-authentication domain
separation and authenticates the envelope version and key ID. It does not bind
an entire envelope to a particular database row or Temporal execution; database
authorization and integrity controls must prevent replay or relocation of a
complete envelope. The scope of
[issue #4392](https://github.com/dsx-ai-factory/infra-controller/issues/4392) uses one
preserved key and does not provide a key-rotation operation.

When `FLOW_DATA_ENCRYPTION_KEY_PATH` is unset, Flow starts with a warning and
continues to serve operations that do not contain firmware authentication data.
Requests with non-empty `authentication_data` or device login overrides fail
with `FailedPrecondition`
before Flow persists or submits the operation. If the variable is set but its
file is unreadable, empty, or does not contain a valid key, Flow fails at
startup. Existing encrypted operations also require the original key when their
firmware-control or credential-aware status activity executes. Operators can enable encryption later
by configuring a persistent key and restarting Flow before submitting firmware
authentication data.

The REST API's generic API-to-site Temporal proxy uses encryption derived from
`siteId` before Flow receives the request. A site ID is not a secret, so this
proxy layer does not provide cryptographic confidentiality from readers who can
inspect Temporal payloads and know the site ID. Flow's secret-key envelopes
protect its own persisted tasks and worker payloads after receipt; they do not
replace the generic proxy's key management.

## Device login overrides for tray power control

In v2.5.0, omit `deviceCredentialOverrides` from single and batch tray
power requests. They use configured credentials. Tray firmware updates
support device overrides in v2.5.0. The power operations below require
[tray power credential overrides](https://github.com/dsx-ai-factory/infra-controller/pull/10289).

Provider admins can supply `deviceCredentialOverrides` to
[`PATCH /v2/org/{org}/nico/tray/{id}/power`](api:PATCH/v2/org/:org/nico/tray/:id/power) or
[`PATCH /v2/org/{org}/nico/tray/power`](api:PATCH/v2/org/:org/nico/tray/power)
with `overrideReadinessCheck: true`.
Supply at least one non-null `bmc` or `nvos` pair with a nonempty
`username` and `password`. The same pairs apply to each tray that reaches
power dispatch.
Use a batch filter for NVSwitch trays when supplying NVOS credentials.
Omitting the field or setting it to `null` uses configured credentials.
Omit a pair to use configured credentials for that login. Rack and NVLink
domain power endpoints ignore the field.

If a request with credentials times out before you receive a task ID,
[list the tasks for each affected tray](api:GET/v2/org/:org/nico/tray/:id/task)
using the same `siteId`. Before retrying, follow the
[task recovery procedure](../operations/flow/overview.md#task-completion-and-recovery)
to check the task status and verify the device state. Each retry is a separate
submission and can repeat the power action.

Flow requires `FLOW_DATA_ENCRYPTION_KEY_PATH` for requests with device
overrides. It encrypts the credentials before storing the power task and
opens them inside the power dispatch activity. The REST-to-site proxy has
the [same confidentiality boundary as firmware requests](#persisted-firmware-authentication).
Deploy matching REST, Site Agent, Flow server and worker versions before
submitting requests with device overrides.

Core uses the supplied pairs for direct power dispatch on supported managers.
Backends that register devices, such as NSM or PSM, can retain the supplied
credentials in their own stores.
An unsupported manager, a non-NVSwitch target with an NVOS pair, or an
unsupported power action can fail the asynchronous task. Power-state
verification uses the existing inventory path. A task can report verification
failure after Core accepted a power command if inventory does not report the
expected state.

## Developer references

- [Local development and service startup](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/flow/README.md)
- [Component manager extension points](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/flow/docs/component-manager-architecture.md)
- [Internal scheduler](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/flow/docs/scheduler-architecture.md)
- [Generated Flow gRPC reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/rest-api/flow/docs/grpc-api.md)
