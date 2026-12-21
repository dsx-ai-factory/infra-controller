# Resource Pool Backends

Resource pools supply values such as addresses, VLAN IDs, and VNIs to existing NICo consumers. A pool selects an allocator without changing what its values mean. Integrated allocation uses NICo's database transaction. A gRPC provider owns its inventory and reservations, while NICo saves the identity and result needed to attach or release each assignment safely.

This page describes backend setup, pool growth, inspection, and recovery. The [configuration field reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#resourcepoolbackendconfig) owns the complete schema. Pool-specific sizing and allocation rules are in [IP Resource Pools](../manuals/networking/ip_resource_pools.md) and [VNI Resource Pools](../manuals/vpc/vni_resource_pools.md). Provider implementers should use the [provider API contract](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/resource-pool-api/README.md).

## Support Boundary

For v2.5.0, use Integrated allocation for every pool. Core rejects a saved
gRPC binding or a newly selected gRPC provider at startup. Declaring an
unused provider does not select it for a pool.

Integrated is the default for new pools. Core builds with [gRPC configuration support](https://github.com/dsx-ai-factory/infra-controller/pull/10733) can select a named gRPC provider for a new pool. The [Postgres backend](https://github.com/dsx-ai-factory/infra-controller/pull/10418) can also serve new pools. Its operator instructions are tracked in [#8571](https://github.com/dsx-ai-factory/infra-controller/issues/8571).

An unused named gRPC backend is validated without reading its certificate files or contacting the provider.

Selecting a backend does not add VPC semantics or let a provider configure routing. The provider protocol contains optional route-target policy fields, but Core rejects assignments carrying that policy. Provider-controlled routing is outside this integration.

## Configure Pools and Backends

Define named backends in the API server configuration. The following example declares an unused provider with mutual TLS:

```toml
[resource_pool_backends.site_allocator]
type = "grpc"
endpoint = "https://allocator.example.net:8443"

[resource_pool_backends.site_allocator.tls]
ca_cert_file = "/var/run/secrets/nico-resource-pool/ca.pem"
client_cert_file = "/var/run/secrets/nico-resource-pool/tls.crt"
client_key_file = "/var/run/secrets/nico-resource-pool/tls.key"
```

Backend names must be nonempty and are matched exactly. Logical pool names must contain a non-whitespace character. `type` is required. The configurations described here use `integrated` or `grpc`. An Integrated declaration accepts neither `endpoint` nor `tls`. A gRPC declaration requires `endpoint` and allows omission of the entire `tls` table.

The endpoint must be an HTTP or HTTPS origin with a host. It cannot contain credentials, a query, a fragment, or a path other than `/`. Certificate or key settings require HTTPS. HTTPS verifies the endpoint hostname or IP address. There is no option to disable verification or override the server name.

### Initial Pool Definitions

Prefer `[pools.<name>]` tables in the file selected by `initial_objects_file`. Keep the site's other initial objects and required pools when updating that file. Authoritative startup requires a `pools` table in at least one source. Core also accepts legacy pool tables in the API server configuration and logs deprecation warnings.

If both files declare the same pool, their parsed definitions, effective backend settings, and provider lookup names must agree. A mismatch prevents startup. Different backend aliases can name the same configuration. When the declarations agree, Core uses the one from the initial-objects file.

InfiniBand PKey selectors live under `ib_fabrics`. See the [field reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#ibfabricdefinition).

The following seed declaration keeps Integrated allocation because it omits `backend`:

```toml
[pools.vpc-vni]
type = "integer"
ranges = [{ start = "10000", end = "20000" }]
```

You can stage the unused gRPC backend and its mounts before selecting it. Selecting it for a new pool requires a Core build with [gRPC configuration support](https://github.com/dsx-ai-factory/infra-controller/issues/8566). Earlier builds fail at startup if a pool selects gRPC or has a saved gRPC binding.

On a supported build, set `backend` to the configuration name and optionally set `remote_pool` to the provider's lookup name.

```toml
[pools.vpc-vni]
type = "integer"
ranges = [{ start = "10000", end = "20000" }]
backend = "site_allocator"
remote_pool = "site-a-vpc-vni"
```

Omitting `remote_pool` uses the logical name, `vpc-vni` in this example. For Integrated, an explicitly supplied `remote_pool` must equal that logical name. The pool's type and ranges retain their existing meaning. Range starts are inclusive, ends are exclusive, and omitted `auto_assign` means `true`.

A saved binding fixes the backend kind, provider authority, value family, and provider pool identity. Editing TOML cannot rebind it or migrate existing Integrated inventory. The `backend` configuration name can change while preserving that identity. The inspection API reads the name stored in the binding, so `resource-pool list` can still show the original alias. The saved `remote_pool` string cannot change, even if another provider lookup name resolves to the same pool. Migration between backends requires separate support.

### Helm Configuration and Mounted Files

The umbrella chart exposes the existing `nico-api.siteConfig.nicoApiSiteConfig`, `nico-api.extraVolumes`, and `nico-api.extraVolumeMounts` values. The example below mounts an existing ConfigMap containing `initial-objects.toml` and an existing Secret containing the three PEM files. Create those objects in the API Deployment's namespace: the Helm release namespace by default, or `nico-api.namespaceOverride` when set. Merge these additions into the site's values and preserve its other configuration and mounts; Helm replaces these strings and lists rather than merging their contents.

```yaml
nico-api:
  siteConfig:
    enabled: true
    nicoApiSiteConfig: |
      initial_objects_file = "/etc/nico/resource-pools/initial-objects.toml"

      [resource_pool_backends.site_allocator]
      type = "grpc"
      endpoint = "https://allocator.example.net:8443"

      [resource_pool_backends.site_allocator.tls]
      ca_cert_file = "/var/run/secrets/nico-resource-pool/ca.pem"
      client_cert_file = "/var/run/secrets/nico-resource-pool/tls.crt"
      client_key_file = "/var/run/secrets/nico-resource-pool/tls.key"
  extraVolumes:
    - name: resource-pool-definitions
      configMap:
        name: nico-resource-pool-definitions
    - name: resource-pool-tls
      secret:
        secretName: nico-resource-pool-tls
  extraVolumeMounts:
    - name: resource-pool-definitions
      mountPath: /etc/nico/resource-pools
      readOnly: true
    - name: resource-pool-tls
      mountPath: /var/run/secrets/nico-resource-pool
      readOnly: true
```

The seed ranges above are illustrative. At an existing site, move its deployed definitions unchanged into the mounted file, or retain them in the legacy source. Copying the example alongside a different legacy `vpc-vni` definition fails the duplicate check. The unused backend and mounts can be staged while pools retain Integrated selection.

The chart defaults to enabling the site configuration. `nico-api.configFiles.nicoApiConfig` can replace the generated base configuration. The binary loads the base configuration, then overlays the site configuration, then `CARBIDE_API_` environment settings. The chart passes the base and site file paths explicitly. Backend settings and legacy pool tables follow this merge order. The separate initial-objects file uses the duplicate checks described above.

The pod's configuration checksum covers chart-rendered base and site configuration, not the contents of the external ConfigMap or Secret. The default Reloader annotation watches the chart's base and site ConfigMaps, not the additional seed ConfigMap. Restart the API Deployment to read changes to `initial-objects.toml`; restarting does not grow an already seeded pool. TLS reload instead depends on updated bytes becoming visible at the mounted paths. Keep private keys in Secret files rather than TOML.

### TLS Trust and Rotation

Omitting `ca_cert_file` uses the native root store; an empty usable root store fails connection setup. Supplying it replaces that store for the provider connection. `client_cert_file` and `client_key_file` must be supplied together. Each configured path must resolve to a regular file containing valid PEM, with a size from 1 byte through 256 KiB. Symlinks to regular files are accepted.

The client rereads configured CA, certificate, and key bytes for each admitted call. Changed bytes cause a new connection, even if the modification time is unchanged. Invalid replacement files fail the new call instead of falling back to the old credentials. Calls already in flight can finish on the old connection. Publish a matching certificate and key together where possible; an intermediate mismatched pair causes calls to fail until both valid files are visible.

Provider calls have fixed limits: five seconds to connect, ten seconds for the complete call, 32 simultaneous calls per shared client, and 4 MiB messages. These are not TOML settings. A full client returns `Busy` rather than queuing indefinitely.

## Startup and Growth

For ordinary Integrated pools, authoritative startup seeds a new pool and saves its definition. If the pool has inventory rows, later seed edits produce drift diagnostics and leave those rows unchanged. If a declared pool has a saved definition but no inventory rows, Core logs `manual recovery required` and skips reseeding. Removing a declaration does not delete its values. Existing inventory without a saved definition is recorded without reseeding. InfiniBand PKey pools retain their separate additive behavior on authoritative startup when InfiniBand is enabled. Listen-only startup skips seeding and may record missing Integrated bindings for existing inventory.

Each mandatory pool that uses Integrated needs at least one free value at startup in either mode. The mandatory pools are `lo-ip`, `vlan-id`, `vni`, and `vpc-vni`. Grow a nearly full pool while an API instance is serving. If every instance is down and an existing mandatory pool is full, the growth RPC has no endpoint, and editing its seed does not restore capacity.

For a new gRPC pool, authoritative startup calls `Describe` with the lookup name before saving the provider identity. It then establishes the first definition. On restart, it resumes the latest saved revision. It replays `Define` only when acknowledgement is missing; a pending successor must finish even if an earlier revision was accepted. Listen-only uses the latest accepted revision without submitting a pending successor and fails if none exists. Both modes call `Describe` to verify provider authority, pool identity, and value domain. A saved acknowledgement alone therefore does not allow startup when the provider is unreachable. Neither `Stats` support nor free remote capacity is a registration readiness condition.

### Grow a Pool

Growth input uses top-level pool names, unlike the `[pools.<name>]` tables in a seed file. Before choosing a VNI range, verify that the data center routing policy covers it, as explained in the [VNI growth example](../manuals/vpc/vni_resource_pools.md#growing-a-pool). The following illustrative delta can be saved as `grow-vpc-vni.toml`:

```toml
[vpc-vni]
type = "integer"
ranges = [{ start = "20000", end = "21000" }]
```

Apply that file with the following command:

```bash
nico-admin-cli resource-pool grow --filename grow-vpc-vni.toml
```

The command produces no output on success. Growth adds eligibility without moving existing assignments or removing values. Its input accepts pool definitions, not `backend` or `remote_pool` selectors, and must preserve the saved value family. IPv4 and IPv6 addresses share a family, but the `lo-ip-v6` consumer specifically requires `type = "ipv6"`. The following rules apply:

- An all-Integrated batch is atomic and may create a new Integrated pool. Existing values are ignored without changing their assignment mode.
- Provider-backed growth accepts exactly one existing pool per request. Mixed batches and batches containing multiple remote pools are rejected before growth takes effect.
- Remote growth saves the exact next definition before calling the provider. Repeating the same normalized eligibility and predecessor reuses a pending request or its accepted revision. A different eligibility change conflicts while a saved definition remains pending.
- Growth of `lo-ip-v6` commits before DPU backfill. A backfill failure does not roll growth back. Some errors include that context only in the `nico-error-mitigation` response metadata and server log; the CLI may display a generic error. Inspect pool capacity, DPU assignments, and the log before retrying. After resolving contention, repeating the same growth request retries backfill without moving completed assignments.

## Inspection and Monitoring

Inspect all pools with the following command:

```bash
nico-admin-cli resource-pool list
```

The columns are `Name`, `Backend`, `Remote Pool`, `Min`, `Max`, `Size`, `Used`, and `Status`. Local inventory supplies the bounds. Remote pools and empty local pools have blank bounds.

- `Known` reports capacity counts.
- Postgres reports `Unknown` once Core finds the accepted definition and configured client. Core does not query the provider database for capacity. For gRPC, `Unknown` means the `Stats` call returned `Unimplemented`, which can also indicate the wrong service endpoint.
- `Unavailable` means Core could not obtain a usable sample.

A per-pool diagnostic, when available, appears on stderr while other rows remain visible. The command attempts the older numeric listing when inspection returns `Unimplemented` or `PermissionDenied`, including older RBAC that rejects an unknown RPC. That fallback can omit binding-only pools and saved backend names, and can itself fail. The table has no freshness column.

The following metrics are observable gauges. Capacity and cleanup sampling run only on authoritative instances; on-demand inspection is separate. Capacity series use the `pool` label with the logical pool name. Cleanup has only the `fresh` label and counts saved cancellation and release requests across all pools. Capacity metrics and cleanup metrics have different sampling contracts:

| Metric | Meaning |
| :----- | :------ |
| `carbide_resourcepool_used_count`, `carbide_resourcepool_free_count` | Capacity counts. Samples are taken immediately and then every 60 seconds. Counts are absent before the first successful sample, after a failed sample, or when the last success is at least 120 seconds old. |
| `carbide_resourcepool_stats_available` | `1` when the latest capacity attempt produced known counts, otherwise `0`, regardless of age. |
| `carbide_resourcepool_stats_fresh` | `1` when the last successful capacity sample is less than 120 seconds old, otherwise `0`, including before the first success. |
| `carbide_resourcepool_stats_last_success_timestamp_seconds` | Unix timestamp of the last successful capacity sample. It is absent before the first success; a later failure retains it. |
| `carbide_resource_pool_cleanup_pending` | Outstanding remote cleanup, sampled every five seconds. It emits nothing before the first successful sample. Failures retain the count; the `fresh` label becomes `false` when that sample is at least 30 seconds old. |

The cleanup sampler also runs in Integrated-only deployments. Listen-only instances run neither sampler nor remote recovery. A stale retained cleanup count is not a fresh confirmation that no work remains.

The counter `carbide_resourcepool_stats_poll_failures_total` records failed observations. Its `backend` label is `integrated`, `grpc`, or `postgres`. Unsupported Postgres statistics do not increment this counter. Its `failure` label is `database`, `timeout`, `unknown`, or `unavailable`. Pool names and error details are log context, not labels. See the [generated metric catalogue](../observability/core_metrics.md).

## Recovery and Limits

An ordinary restart uses the current NICo database and resumes saved allocation and cleanup requests with their original identities. A lost provider reply does not prove that allocation failed. The same request is recovered or cancelled before its owner slot can be reused. Operators should inspect the error and provider availability rather than delete saved records to make the slot available.

If you remove the last pool declaration for a provider authority, keep at least one compatible backend entry under a name recorded in that authority's saved bindings. Core needs that connection for startup and recovery.

A saved `Define` request without a recorded acknowledgement may have been accepted remotely. Fix connectivity, credentials, or a provider problem that can accept that same request, then retry the operation or authoritative startup. Editing the pool declaration does not replace the saved request. There is no supported command or API to replace or cancel an invalid saved definition.

Restoring an older database backup is different from restarting with the current database: provider reservations may have advanced beyond the backup. No generic procedure for offline restore, fencing writers, or auditing ownership is qualified by this implementation. Do not start a live clone against the same provider identities.
