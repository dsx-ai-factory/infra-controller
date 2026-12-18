# Upgrade Kea to 3.0 LTS

## Direct upgrade

A site using the chart-generated IPv4 configuration with a single catch-all subnet can upgrade directly from Kea 2.2 if its existing subnet ID is `1`. The target chart supplies the Kea 3 defaults. No preparation release or Core database migration is required.

1. **Check what the replacement must keep.** Confirm subnet ID `1`, the DHCP server identifier clients receive in ACK option 54, and the storage backing the lease file. The stock chart uses pod-local storage. If there are active leases, [retain the store or check eligibility for IPv4 reacquisition](#choose-how-to-handle-ipv4-leases) before replacing the pod. An empty site with no lease state to preserve can start with an empty store.
2. **Apply the matching release.** Render the site values. Keep the existing subnet ID. If the target identifier differs from the client's ACK or the render leaves it unpinned, [check the identifier handoff](#hand-off-the-ipv4-server-identifier) before rollout. Deploy the new chart configuration, Kea image, and matching NICo hook together. Hand off to one serving writer and keep the old image and configuration available for [rollback](#verify-service-and-rehearse-rollback).
3. **Verify service.** Check DHCP startup, then renew an existing lease through its site relay, or acquire one if the site started empty. Verify the expected Core address and server identifier in the ACK and confirm the client can use the address.

For subnet or pool overrides, custom hooks, HA, raw JSON or external ConfigMaps, review the [configuration changes](#configuration-changes) before rollout. For hook path overrides, also check the [allowed paths](#restricted-file-paths). If site DHCPv6 is enabled, [check its lease store and relay](#sites-with-dhcpv6) before changing the shared Core image.

## Deployment and recovery

### Choose how to handle IPv4 leases

**Retain existing leases by default.** Check the mount at the configured lease filename. The target chart mounts an `emptyDir` at `/var/lib/kea`. It survives a container restart in the same pod and disappears on pod replacement. Older deployments can lose leases even on container restart. [Take a consistent copy](#take-a-consistent-lease-copy), keep the old-format backup, and mount a separate retained copy at the configured path. Site tooling must provide the retained mount and prevent the chart's `RollingUpdate` from overlapping writers. Check startup and lease-file cleanup (LFC) for conversion errors, then verify that a client renews with the same subnet ID and an extended expiry.

**Use an empty store with active clients only for a tested IPv4 maintenance handoff.** For a single NICo-managed writer, match every effective unexpired lease across the active and rotated files to the same MAC and IPv4 address on its intended Core interface. Core records the assignment. A fresh memfile loses timers, client history and declined-address state. Retain the store if any binding is unmatched, other lease state must survive, or uninterrupted renewal is required.

Before choosing reacquisition, test a relayed rebind and a new allocation followed by renewal with the candidate hook and Core. In the maintenance window, quiesce the old writer, recheck the assignments, and preserve the information needed for rollback before removing ephemeral storage. Verify a management client reacquires its expected address through the real relay and can reach its service. Track outstanding clients until they renew, reacquire or their leases expire.

### Take a consistent lease copy

Use a site-tested snapshot or quiesce all writes, including background reclamation and LFC. Blocking DHCP traffic alone leaves these writers active. Copy the complete directory, including rotated files such as `.2`, and any persisted server identifier. Verify the source container identity and file contents across the copy. Keep a writable-layer source container running and an `emptyDir` source pod in place until verification succeeds. Stop the transfer if a consistent copy is unavailable.

### Hand off the IPv4 server identifier

Use this procedure if the identifier in clients' ACKs changes. An explicit `config.kea.serverIdentifier` must be a single IPv4 address or rendering fails. If unset, the structured chart uses the first comma-separated entry in the enabled `externalService`'s `metallb.universe.tf/loadBalancerIPs` annotation if that entry is IPv4. With neither source, Kea can advertise the pod address, which can change on replacement even when the rendered configuration is identical. In raw or external JSON, pin `dhcp-server-identifier` in `Dhcp4.option-data`. Combining an explicit structured identifier with a raw override fails chart rendering.

- **For uninterrupted renewals**, verify a client can renew at T1 through each old identifier, receives the new identifier in the ACK, and can renew there next time. Keep each old path until its leases have moved or expired. Use observed ACKs and lease timers to determine when it can be retired.
- **For a maintenance handoff**, verify the client can rebind through its relay at T2 before expiry. After expiry the client must stop using the address and acquire a new lease. Test a fresh allocation separately. The NICo hook drops unrelayed packets, so exercise the actual VLAN, relay and option 82 where used.

When changing the serving configuration, start a fresh daemon process. Reloading the [NICo hook](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/dhcp/src/kea/ffi.rs) inside a running Kea 2.2 daemon can fail with `DHCP4_CONFIG_UNRECOVERABLE_ERROR` when it registers its logger a second time.

### Sites with DHCPv6

Both DHCP Deployments use the same Core image. The [DHCPv6 chart](dhcpv6-deployment.md#network-and-identity-requirements) replaces the pod and uses pod-local memfiles. Retain the subnet IDs and server DUID, and use a site-tested [consistent lease copy](#take-a-consistent-lease-copy) to transfer the store. If the site cannot transfer it, defer the shared Core image upgrade. Verify allocation and renewal through the IPv6 relay, including boot options and NTP option 56. Tenant-side DPU traffic exercises a separate path.

### Verify service and rehearse rollback

Use the [recovery procedure qualified for the site](#build-and-validation). If the identifier changed, account for clients holding either identifier on rollback and verify the identifier they receive.

1. Before reverting the release or restoring the pre-upgrade Core database, block DHCP client traffic at the site relays and keep it blocked across the Helm redeployment. Quiesce the Kea writers and [save the lease files](#take-a-consistent-lease-copy) for each enabled address family. Quiesce Core address writers, including ingestion and operator changes, then take a final post-cutover Core database backup. Use it to identify IPv4 assignments and reservations, including the address, owning interface or reserved MAC, and allocation type. Include IPv6 ownership at dual-stack sites. Plan for clients to lose connectivity if their leases expire while DHCP is blocked.
2. Compare those records and the active leases with the pre-upgrade backup. An address assigned after cutover can appear free in the backup. If the site has no tested way to recover an active binding or reservation, including one for an interface absent from the backup, stop before restoring Core and pursue a [forward fix](../../RELEASE.md#upgrade-and-downgrade-support).
3. Keep relay traffic blocked and all writers other than the recovery operator quiesced through the restore and redeployment. Reconcile the saved assignments and reservations with the restored Core records. Account for expirations during the outage. Verify each still-active IPv4 lease against its intended MAC, interface, and address. Prepare the appropriate lease store as described below before starting the prior Kea writer. Resume ordinary Core writes and relay traffic after verifying ownership and storage for each enabled family.

- **Retained store.** Restore a reconciled copy readable by Kea 2.2, with the old image, matching hook and configuration. Verify that clients with old and newly allocated leases can renew. Include LFC and a restart when rehearsing recovery.
- **Fresh IPv4 store.** Recheck Core ownership of every still-valid pre-cutover binding and active post-cutover address. Exercise reacquisition with the old hook before relying on this path. Restore the matching old configuration.

## Configuration changes

Kea 3 requires explicit, stable subnet IDs. These identify Kea subnets. A single catch-all can serve many Core network segments. The structured chart emits ID `1` for the shipped IPv4 and IPv6 catch-all subnets. An IPv4 override containing a single subnet without an ID also defaults to `1`. For an existing installation, verify that this matches its effective configuration and lease records before upgrading. For multiple IPv4 subnets, supply each existing ID under `nico-dhcp.config.kea.subnet4[].id`; rendering rejects omitted, duplicate, non-integer, zero, and out-of-range IDs. Usable IDs are `1` through `4294967294`.

Read the old server's effective configuration through its existing `config-get` control channel, where configured, and compare the `subnet_id` values in retained lease records. Do not derive IDs from the new list order or renumber existing subnets. An ID is a persistent lease association, not a display index.

```yaml
nico-dhcp:
  config:
    kea:
      subnet4:
        - id: 42 # Existing subnet ID.
          subnet: "192.0.2.0/24"
          pools: ["192.0.2.10-192.0.2.20"]
```

The IPv4 catch-all pool is `0.0.0.1-255.255.255.254`. Kea 3 treats an allocator result of `0.0.0.0` as pool exhaustion before invoking the NICo lease-selection hook, so the previous zero-based pool can suppress the first offer after startup. Update equivalent raw configurations and site overrides. NICo still supplies the actual client address; the pool excludes only the unspecified and limited-broadcast addresses.

The generated IPv4 and IPv6 configurations explicitly set `"cache-threshold": 0.0`. This retains the previous disabled lease-caching behavior instead of adopting Kea 3's `0.25` default. This setting is separate from the NICo hook's API-response cache. Kea requires a JSON floating-point literal here; integer `0` is rejected.

The generated configurations also set `"multi-threading": { "enable-multi-threading": false }`, preserving the Kea 2.2 production default. Kea 3 otherwise enables multithreading and automatically sizes the worker pool. The integration tests explicitly use four workers to retain concurrent-hook coverage; that test setting does not change the chart's production default.

IPv4 configurations supplied through `config.keaConfigJsonRaw` or an external ConfigMap (`config.enabled: false`) remain operator-owned. The chart does not apply its structured defaults to them. Add explicit subnet IDs, the floating-point cache setting, and an explicit threading policy, and validate the pool, hooks, and file paths before deployment. Keep a stable IPv4 server identifier where available. If it changes, follow the [IPv4 server identifier handoff](#hand-off-the-ipv4-server-identifier). Preserve the existing IPv6 server DUID.

For external IPv4 ConfigMaps (`config.enabled: false`), coordinate image and configuration activation through the site's deployment tooling. A single Git commit does not guarantee reconciliation order. The chart references a fixed ConfigMap name without a checksum. Reloader can trigger a restart if installed. Otherwise restart the Deployment explicitly. Either stage a versioned ConfigMap and update both the Deployment reference and Reloader annotation, or stop the writer while updating the fixed-name configuration and image. Keep each daemon paired with its hook path. Chart-managed configurations roll out through a checksum annotation.

Keep custom lease filenames in raw JSON or an external ConfigMap. The structured chart cannot express a custom `lease-database.name`. Check custom hooks, SQL backends and HA peers against the [ISC upgrade notes](https://kb.isc.org/docs/en/things-to-be-aware-of-when-upgrading-to-kea-300). SQL backends require the appropriate `isc-kea-mysql` or `isc-kea-pgsql` package, database hook, and schema migration. Mixed Kea 2.x/3.x HA peers are unsupported.

If a custom DHCPv6 configuration embeds vendor suboptions in a raw option 17 payload, migrate them to Kea's vendor option space. Kea 3 rebuilds option 17 when preparing replies. For example, set `vendor-opts` to enterprise number `5703`, keep the original option 17 `always-send` setting on that entry, and put each suboption in `space: vendor-5703`. Set `always-send: true` on each suboption that must be delivered. Requesting option 17 alone does not request its suboptions. Enterprise 4491 (CableLabs) also supports explicit requests for individual suboptions.

Kea selects one configured value per suboption code. Verify the resulting suboptions on a client reply, especially if the old payload included repeated codes. See [ISC's DHCPv6 vendor option configuration](https://kea.readthedocs.io/en/kea-3.0.5/arm/dhcp6-srv.html#dhcpv6-vendor-specific-options).

## Restricted file paths

NICo container images set `KEA_HOOKS_PATH=/usr/lib/kea/hooks`, and the chart uses `/usr/lib/kea/hooks/libdhcp.so` on both architectures. Remove old architecture-specific `hookLibraryPath` overrides when using these images. Rewrite paths in `additionalHooksLibraries` and operator-owned configurations to the approved directory while retaining the required hook entries. The pinned `isc-kea-hooks` package preserves the public hooks previously included in Debian's `kea-common`, including HA, lease commands, and statistics commands; NICo images expose them in the same approved directory. Custom hooks must be installed there; an absolute path outside it fails validation.

Both DHCP deployments use the same configured image and chart `env` map. With `dhcp.v6Enabled: false`, a custom image or `env.KEA_HOOKS_PATH` can select another directory if every configured hook path is updated together. With IPv6 enabled, retain `KEA_HOOKS_PATH=/usr/lib/kea/hooks`: the generated IPv6 configuration fixes the hook path to `/usr/lib/kea/hooks/libdhcp.so`.

Default memfiles remain under `/var/lib/kea`, and default logging goes to stdout. Custom lease, file-log, and UNIX control-socket locations must match `KEA_DHCP_DATA_DIR`, `KEA_LOG_FILE_DIR`, and `KEA_CONTROL_SOCKET_DIR`, respectively. Kea also checks the control-socket directory's permissions; use `0750`. Keep these directories narrowly scoped and writable only as required. Do not use `-X` to disable security checks.

Native integration tests set the approved hook directory to their compiled-library directory and the data directory to the actual temporary lease-file directory.

If you used `dev/deployment/devspace/prepare-ubuntu-host-for-dev.sh` to prepare an Ubuntu development host for Kea 2, rerun it once from the updated checkout while tests are idle. This full host setup installs the pinned Kea packages and adds the developer to `_kea`, the group allowed to run the daemons. Start a fresh login session to activate the new group membership. See the [Ubuntu host preparation instructions](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/deployment/devspace/README.md#ubuntu-host-preparation).

The container runtime directories and lease-cleanup executable retain the package's restricted modes but are owned by root, matching NICo's daemon user. The executable retains `_kea` group access. ISC's default `_kea` ownership otherwise requires root to override filesystem permissions, which the native AppArmor profile blocks. A mounted lease directory must also be writable by the configured daemon user.

On hosts running kind, Kea containers inherit the host's native Kea AppArmor profiles when present. The host setup script grants access to the container PID, hook, and certificate paths and reloads those profiles. Keep them in enforce mode.

## Build and validation

For teams building or qualifying a site release, ship the daemon and hook from the same NICo revision and [pinned Kea package](https://github.com/dsx-ai-factory/infra-controller/blob/main/dev/docker/kea.version) on both architectures. Validate the rendered configuration with `kea-dhcp4 -t /path/to/kea_config.json` and `kea-dhcp4 -T /path/to/kea_config.json` inside the candidate image, with the deployment's paths, certificates and hook parameters. The second check also loads the hooks. Use the corresponding `kea-dhcp6` checks after resolving the IPv6 interface placeholder.

Before promoting a release, exercise the selected handoff once per distinct deployment, storage and relay arrangement on an isolated network. Acquire a lease on Kea 2.2, upgrade, renew or reacquire as planned, and allocate a second address. For retained storage, restart Kea 3 after LFC and verify that both leases reload and renew. If recovery includes a Core database restore, rehearse capturing and reconciling an assignment made after the pre-upgrade backup. Verify that the site can keep writers quiesced across redeployment. Exercise rollback with both clients through the applicable site relays. Check the addresses, expiry, subnet IDs, server identifiers, DNS/NTP and boot options, API records, and metrics. Use the matching NICo hook and Core API. Repeat qualification when an affected configuration or network path changes.

Container builds and native setup use ISC's signed public `kea-3-0` repository and the exact package version in `dev/docker/kea.version`. The repository key is checked in with fingerprint `9DA570BB192211885E4EB280B16C44CD45514C3C`. The allocation and CSV utility libraries are rebuilt from checksum-verified ISC source with NICo's [DHCPv6 handoff contract](dhcpv6-deployment.md#kea-runtime-compatibility); the remaining ISC package files retain their original content. Stock packages alone cannot load the DHCPv6 hook. The distro's older `kea-common` package must be removed from native development hosts so obsolete libraries cannot be selected when linking the hook.

The DHCP tests execute the compiled hook inside real Kea daemons. They cover packet options, stateful and stateless exchanges, retained leases, release/decline/expiry, and restarts. The migration also covers import of the legacy DHCPv6 memfile schema. From the repository root, run the task that builds the pinned compiler image and runs the tests inside it.

```bash
cargo make test-dhcp-docker
```

From the same directory, run the `nico-dhcp` chart tests with the `helm-unittest` plugin. See the [plugin setup instructions](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#running-tests-locally).

```bash
helm unittest helm/charts/nico-dhcp
```

Deployment validation must still exercise the site's API, certificates, storage, relay topology, and any additional hooks. See the [Kea 3.0.0 release notes](https://downloads.isc.org/isc/kea/3.0.0/Kea-3.0.0-ReleaseNotes.txt) and [ISC package documentation](https://kb.isc.org/docs/isc-kea-packages) for upstream compatibility details.

The migration is tracked in [issue #8084](https://github.com/dsx-ai-factory/infra-controller/issues/8084). The DHCPv6 boot-stage handoff in [#9107](https://github.com/dsx-ai-factory/infra-controller/pull/9107) requires the patched Kea 3 runtime. Refer to [Kea Runtime Compatibility](dhcpv6-deployment.md#kea-runtime-compatibility). See [ISC downloads](https://www.isc.org/download/#Kea) for LTS maintenance dates.
