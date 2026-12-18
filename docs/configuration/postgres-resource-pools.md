# Configure a Postgres Resource Pool

This example sets up the required `vpc-vni` pool **before a new site's first startup**. The Postgres provider runs inside `nico-api` and commits reservations to a dedicated database. At an established site, select Postgres only for a new logical pool. Each existing pool keeps the backend that issued its allocations. New pools that omit a backend use Integrated. [Configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#resourcepoolbackendconfig)

## Initialize the Inventory

Provision a dedicated UTF-8 Postgres database and a schema owned by the initialization role. Set `fsync = on` and `synchronous_commit = on` for crash durability. Set both the owner and runtime roles' database-specific `search_path` to the provider schema. The Helm migration Job targets Core's database. Run the provider initializer separately.

Save the full intended range in `inventory.toml`. This example gives provider pool `tenant-vnis` VNIs 10000 through 11999. Substitute the range assigned by your site's network team. It must match the gateways' route-target policies and exclude other site VNI pools and any fixed FNN Admin VPC VNI. Installed Postgres inventory is immutable. [VNI range planning](../manuals/vpc/vni_resource_pools.md#sizing-pools)

```toml
authority_id = "dc1-network"

[pools.tenant-vnis]
type = "integer"
ranges = [{ start = "10000", end = "12000" }]
```

Run the following command with the locally built `carbide-api`. In Kubernetes, use a one-off Job with the incoming API image, its executable (`/opt/nico/nico-api` or `/opt/carbide/carbide-api`), the inventory file, and the database CA mounted at `/run/pool-ca/ca.pem`. Give the initializer the schema owner's **raw password** through `PGPASSWORD` from a Secret. Set `POOL_OWNER_URL` to the password-free provider URL, for example `postgresql://pool_owner@pool-db.example.net/pools?sslmode=verify-full&sslrootcert=/run/pool-ca/ca.pem`. The hostname must match the server certificate.

```bash
carbide-api migrate --resource-pool-datastore="$POOL_OWNER_URL" \
  --resource-pool-config inventory.toml
```

Supply both flags. The explicit URL selects the provider database independently of Core's `DATABASE_URL`. The initializer validates the file, applies the provider schema, and commits each new pool separately. If an installed definition differs, it stops and names the pool. Restore its original definition and rerun the file. Identical entries succeed, including those committed before the error.

After initialization, grant the runtime role the privileges in this table.

| Object | Privileges |
| --- | --- |
| Provider database and schema | `CONNECT` on the database and `USAGE` on the schema |
| `provider_pool` | `SELECT` |
| `provider_definition` | `SELECT`, `INSERT` |
| `provider_operation` | `SELECT`, `INSERT`, `UPDATE` |
| `provider_reservation` | `SELECT`, `INSERT`, `DELETE` |

## Select the Provider

Create the `pool-databases` Secret in the API Deployment's namespace. Store the CA in `ca.pem` and one literal URL for the runtime role in `network-url`. Percent-encode reserved characters in the URL's username and password. This example encodes the fictional password `sample#pass` as `sample%23pass`.

```text
postgresql://pool_runtime:sample%23pass@pool-db.example.net/pools?sslmode=verify-full&sslrootcert=/run/pool-databases/ca.pem
```

Core trims surrounding whitespace and accepts up to 64 KiB of UTF-8 text. Supplying the password in this file avoids a synchronous passfile lookup.

Merge this excerpt into the umbrella chart values. Helm replaces the `nicoApiSiteConfig` string and each volume list as a whole, so retain the site's other settings and mounts. Place the root key `initial_objects_file` **before the first TOML table header**. The chart enables the site file by default. For a direct `run`, pass it with `--site-config-path`. The API loads base configuration, site overrides, then environment overrides.

```yaml
nico-api:
  siteConfig:
    enabled: true
    nicoApiSiteConfig: |
      initial_objects_file = "/etc/nico/seed/initial-objects.toml"

      [resource_pool_backends.network]
      type = "postgres"
      authority_id = "dc1-network"
      database_url_file = "/run/pool-databases/network-url"
  extraVolumes:
    - name: pool-databases
      secret:
        secretName: pool-databases
    - name: pool-seed
      configMap:
        name: nico-initial-objects
  extraVolumeMounts:
    - name: pool-databases
      mountPath: /run/pool-databases
      readOnly: true
    - name: pool-seed
      mountPath: /etc/nico/seed
      readOnly: true
```

Before starting the API, create the `nico-initial-objects` ConfigMap in the same namespace. Store the site's complete initial-objects file under the key `initial-objects.toml`, including the following definition. If your chart profile already declares `[pools.vpc-vni]` in its site TOML, **replace that declaration with this one in the seed file**. Keeping the profile's Integrated declaration alongside this Postgres selection fails startup. Preserve the other required pools (`lo-ip`, `vlan-id`, and `vni`) and site objects.

```toml
[pools.vpc-vni]
type = "integer"
backend = "network"
remote_pool = "tenant-vnis"
ranges = [{ start = "10000", end = "11000" }]
```

Here `vpc-vni` can allocate VNIs 10000 through 10999 from `tenant-vnis`. Verify this seed range against the site's VNI plan. The `nico-pre` VNI agreement check reads the TOML embedded in Helm values and skips ranges supplied only through this mounted file. Omitting `remote_pool` uses the logical pool name. Core saves the pool's association with its issuing backend. Keep the backend definition and credential mount available after removing a pool from the seed file.

Pools can share `network`. To use a second independent database, give it another backend name, `authority_id`, and URL key. If two selected backend names identify the *same* authority, Core requires identical backend settings, including the `database_url_file` path.

## Operate the Pool

- **Startup.** An `opening resource-pool backend` error names the backend whose credential file or connection failed. When checking a new pool, `Internal` can indicate a missing provider schema and `NotFound` a missing inventory entry. Check the initializer, authority, and provider pool ID.
- **Inspection.** For this example, `nico-admin-cli resource-pool list` shows `PostgreSQL (network)` and `tenant-vnis`. Size, Used, and Status display `Unknown` because Postgres does not report capacity. Min and Max are blank. Core can show this row while the provider database is offline. `Unavailable` means Core could not obtain the saved definition or client. [Resource Pool List](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/resource-pool/resource-pool-list.md)
- **Growth.** To make the remaining VNIs eligible, submit a file containing only the top-level `[vpc-vni]` table with `type = "integer"` and `ranges = [{ start = "11000", end = "12000" }]`. Core can accept ranges outside installed inventory. The provider allocates only values that belong to both the inventory and Core's eligibility range. [Resource Pool Grow](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/resource-pool/resource-pool-grow.md)
- **Fixed DPU loopbacks.** Use Integrated for a loopback pool when declaring fixed addresses on expected machines. Admission checks these addresses in Integrated inventory. Automatic DPU loopback allocation can use a provider. [IP Resource Pools](../manuals/networking/ip_resource_pools.md#deterministic-dpu-loopback-reservations)
- **Forward updates.** This procedure assumes a coordinated forward update with one active `nico-api`. The chart defaults to one replica with `RollingUpdate`, which can briefly overlap Pods. When the provider schema changes, run the incoming initializer with the original inventory before starting the new API.
- **Credential rotation.** Give a new runtime login the same grants and schema search path. Update the URL in the Secret and restart the API, since the chart's config checksum omits this Secret. Before retiring the old login, check `pg_stat_activity` on the provider database for a connection from the replacement API under the new role. Changing a password in place can interrupt new connections until the API loads the updated Secret.

## Recover an Interrupted Operation

If a grow reply is lost, repeat the same growth input. Authoritative startup also replays a saved, unacknowledged pool definition. A foreground resource create has its own retry behavior. For example, check for the intended VPC before repeating a VPC create whose reply was lost. A new create can receive a second ID and VNI.

If the initial provider check fails before Core saves a definition, correct the configuration and restart. For a saved definition, use the reported pool, binding, and status to check the provider database, schema, runtime grants, and inventory. After fixing a condition that prevented the provider from accepting the same definition, retry authoritative startup or the identical growth request. If the saved definition itself must change, startup can keep failing. Core has no supported procedure to replace or cancel it. Changing the seed or grow file leaves that request pending.

Include each independent provider database in backup planning. Core stores the bindings and request identities, while Postgres stores reservations and their history. Restoring only one side can leave a live VNI available for a second allocation. Independent database restores, clones using a live authority, and cross-version rollbacks have no supported recovery procedure. [Postgres recovery tracking](https://github.com/dsx-ai-factory/infra-controller/issues/8572)
