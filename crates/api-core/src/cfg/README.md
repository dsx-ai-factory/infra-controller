# NICo API Configuration Reference

This document describes every section and field in the `nico-api-config.toml`
configuration file, which is deserialized into `NicoConfig` (defined in
`file.rs`). Fields are listed in declaration order. Defaults are noted where
applicable.

Unknown fields are reported after the base file, optional site override, and
`CARBIDE_API_` environment values are merged. They produce warnings by default
so configuration can be deployed ahead of the supporting binary. Set
`deny_unknown_fields = true` to reject them during startup. Diagnostics include
the invalid key's full section path and source. Names inside intentionally
dynamic maps, such as pool names and rack-profile IDs, remain user-defined;
fields within each map value must still match the documented schema.

NICo accepts the legacy `rack_validation_config` section for upgrade compatibility and ignores its contents. Rack validation has been removed.

The removed `force_dpu_nic_mode`, `rack_management_enabled`, and
`site_explorer.explore_mode` keys are explicitly recognized, ignored, and
reported as deprecation warnings. Use `site_explorer.dpu_policy` instead of
`force_dpu_nic_mode`. `rack_management_enabled` lost its last runtime consumer
when [PR #1583](https://github.com/NVIDIA/infra-controller/pull/1583) made
Expected Machine lookup during DHCP discovery unconditional. Site Explorer
always explores through nv-redfish, so `explore_mode` no longer selects a
backend; a site that set it to `libredfish` or `compare-result` now explores
through nv-redfish. Remove the deprecated keys from site configuration;
compatibility parsing does not restore their former behavior.

---

## `NicoConfig` (top-level)

| Field | Type | Default | Group | Description |
| ------- | ------ | --------- | ------- | ------------- |
| `listen` | `SocketAddr` | `[::]:1079` | `server` | Socket address for the gRPC API server. |
| `listen_only` | `bool` | `false` | `server` | Run passively (no background services, RPC/web only). Used in dev mode. |
| `metrics_endpoint` | `Option<SocketAddr>` | — | `integrations` | Socket address for the Prometheus `/metrics` HTTP server. |
| `alt_metric_prefix` | `Option<String>` | — | `integrations` | Alternative metric prefix emitted alongside `carbide_` for dashboard migration. |
| `database_url` | `String` | **required** | `server` | Postgres connection string for all persistent state. |
| `max_database_connections` | `u32` | `1000` | `server` | Maximum database connection pool size. |
| `deny_unknown_fields` | `bool` | `false` | `server` | Reject unknown configuration fields instead of logging warnings and continuing. |
| `database_pool_acquire_timeout` | `Duration` | `30s` | `server` | How long a caller may wait for a connection from the pool before the attempt fails (sqlx's own default); trips on a stalled database or a saturated pool alike. Must be greater than zero (startup rejects `0`). |
| `database_pool_idle_timeout` | `Duration` | `10m` | `server` | Idle time after which the pool closes a connection, keeping the pool's own reaping well inside the Postgres server's 60-minute idle-session reaper. Must be greater than zero (startup rejects `0`). |
| `database_pool_max_lifetime` | `Duration` | `30m` | `server` | Maximum age of a pooled connection before it is recycled, so the pool re-balances onto the current primary after a database failover. Must be greater than zero (startup rejects `0`). |
| `database_startup_retry_timeout` | `Duration` | `5m` | `server` | How long to keep retrying the initial database connection at startup before giving up, so a transient outage (failover, rolling upgrade, DNS blip) doesn't take the process down. Retries use exponential backoff between attempts, starting at 1s and capped at 30s; each attempt itself is bounded by whatever time remains in this window (independent of `database_pool_acquire_timeout`), so total startup time never exceeds it. The last connection error is reported once the window elapses. `0` disables retrying: fail on the first attempt, bounded only by `database_pool_acquire_timeout` (the old behavior). |
| `admin_lock_admission_permits` | `Option<usize>` | unset | `server` | Permits of the admission gate in front of the admin-segment advisory locks: how many flows (DHCP discovery, machine discovery, Site Explorer machine creation) may hold an open transaction while waiting on those locks. Must be 1 to 256, and startup rejects other values. When unset, the `ADMIN_LOCK_ADMISSION` environment variable applies, clamped to the same range, then 16. Read at startup. A change needs a restart. Site Explorer creates at most `site_explorer.machine_creation_concurrency` hosts at once and clamps that to at most one below this count. With a count of 1 it still runs one creation at a time, which holds the only permit while it runs. |
| `api_admission_control` | `ApiAdmissionControlConfig` | *(see below)* | `server` | Fair per-client admission with global execution and pending-request limits for gRPC and admin HTTP business requests. |
| `ib_config` | `Option<IBFabricConfig>` | — | `hardware` | InfiniBand fabric configuration (see [IBFabricConfig](#ibfabricconfig)). |
| `asn` | `u32` | **required** | `networking` | Autonomous System Number, fixed per environment. Used by nico-dpu-agent for `frr.conf` BGP routing. |
| `dhcp_servers` | `Vec<Ipv4Addr>` | `[]` | `networking` | DHCP server addresses announced to DPUs during network provisioning. |
| `dhcpv6_server_preference` | `Option<u8>` | — | `networking` | Optional DHCPv6 Preference value emitted by DPU servers only in ADVERTISE messages. Accepts `0` through `255`; omission leaves the option absent and uses the protocol preference of zero. An explicit `0` remains present. Clients prefer larger values. Receiving an ADVERTISE with `255` causes immediate selection of that server without waiting for additional ADVERTISE messages. Core reads this setting only at startup; restart Core after changing it. During rolling upgrades, a DPU emits an explicitly configured value only when Core, its DPU agent, and its DHCP server support the field. An older component omits or ignores the field, preserving the default absence. |
| `ntp_servers` | `Vec<IpAddr>` | `[]` | `networking` | Site-level NTP server IP addresses (IPv4 or IPv6) used for BMC time configuration. IPv4 entries are returned in `DiscoverDhcp` responses for DHCPv4 option 42. DPU agents use IPv4 entries for option 42 and IPv6 entries for DPU-local DHCPv6 option 56, retaining the service-discovered fallback independently for each family without a valid site-configured entry. |
| `route_servers` | `Vec<String>` | `[]` | `networking` | Route server IPs for L2VPN Ethernet Virtual network support. |
| `enable_route_servers` | `bool` | `false` | `networking` | Enables route server injection into DPU FRR configs for L2VPN. |
| `deny_prefixes` | `Vec<IpNetwork>` | `[]` | `networking` | IPv4 and IPv6 CIDR prefixes that tenant instances are blocked from reaching. FNN generates family-specific NVUE ACL policies; all non-FNN virtualizers apply the IPv4 prefixes only. |
| `site_fabric_prefixes` | `Vec<IpNetwork>` | `[]` | `networking` | IPv4 and IPv6 prefixes assigned for tenant use within this site. With `mutual_isolation`, ETV enforces the IPv4 prefixes with an isolation ACL only when the rendered DPU configuration has no NSG. An NSG replaces that ACL. With `open`, that ACL is not installed. On upgrade, authoritative Core scans persisted Ready and Deleting operator-managed SitePrefixes even when this list is empty. It assigns an unparented legacy VpcPrefix when exactly one operator root contains it; ambiguous parentage blocks startup. With a nonempty list, missing parentage also blocks startup. Listen-only replicas require an authoritative Core to assign unresolved lineage first. See [SitePrefix retirement and admission](#siteprefix-retirement-and-admission) for cleanup and request rules. |
| `site_fabric_null_routes` | `Option<Vec<IpNetwork>>` | Inherited roots | `networking` | IPv4 and IPv6 prefixes installed by FNN as blackhole routes under `mutual_isolation`. Omission combines `site_fabric_prefixes`, every retained tenant-managed SitePrefix, and removed operator-managed roots retained by an exact VpcPrefix reference, a contained VpcPrefix without parentage, or a contained VPC-attached direct NetworkPrefix, reducing them to their minimal exact union. Direct prefixes retain retiring roots while their segment exists and no Ready operator root fully covers them, including during draining. Adding or restoring Ready operator coverage releases those roots without deleting the segment. VpcPrefix references remain until hard deletion. An explicit list is authoritative: each CIDR uses its network address and exact duplicates are removed, but parent, child, and adjacent entries are not aggregated. Under mutual isolation, new tenant roots require an equal or broader explicit route; startup rejects an override that leaves any retained tenant root uncovered. An empty list (`[]`) installs no null routes and cannot support tenant roots under mutual isolation. Routes use administrative distance 250, so an authorized import wins only when it is at least as specific as the applicable blackhole. An effective `/0` null route and `leak_default_route_from_underlay = true` for the same address family are unsupported because the imported default wins the equal-prefix distance comparison. With `open`, the routes are not installed and tenant coverage is not required. Refer to [SitePrefix isolation rules](#siteprefix-isolation-rules) and [overlap checks](#tenant-prefix-overlap-checks). |
| `tenant_prefix_overlap_enabled` | `bool` | `false` | `networking` | Site opt-in for [tenant prefix overlap checks](#tenant-prefix-overlap-checks). Keep disabled through the [database cutover](#prefix-overlap-database-cutover). Enablement also requires DPU readiness and [site qualification](https://github.com/dsx-ai-factory/infra-controller/issues/3902). |
| `max_site_prefixes_per_tenant` | `u32` | `8` | `networking` | Maximum tenant-managed SitePrefixes retained for one tenant at this site. Prefixes awaiting removal still count against this limit and keep their CIDR reserved. |
| `max_site_prefix_isolation_rules` | `u32` | `64` | `networking` | Maximum compacted legacy DPU site-prefix input for new tenant-root admission under mutual isolation; accepts `0` through `64`. Open isolation does not enforce this limit. This is not an FNN route-capacity limit. Refer to [SitePrefix isolation rules](#siteprefix-isolation-rules). |
| `anycast_site_prefixes` | `Vec<Ipv4Network>` | `[]` | `networking` | Aggregate IPv4 prefixes containing tenant-announced prefixes (e.g., BYOIP). **Deprecated.** Use [`routing_profiles.allowed_anycast_prefixes`](#fnnroutingprofileconfig) instead. |
| `common_tenant_host_asn` | `Option<u32>` | — | `networking` | ASN that tenants use to peer with the DPU. If unset, any ASN is accepted. |
| `vpc_isolation_behavior` | `VpcIsolationBehaviorType` | `MutualIsolation` | `networking` | VPC isolation policy: `mutual_isolation` or `open`. Set at installation; changing it on an existing site is not supported. |
| `host_naming_strategy` | `HostNamingStrategyKind` | `IpAddress` | `machines` | How new machine hostnames are derived: `ip_address` (IP-derived, e.g. `10-1-2-3`; the default and backwards-compatible), `fun` (stable adjective-noun handles like `wholesale-walrus`), `serial_number` (a machine's hardware serial -- the primary interface gets the bare serial, secondary interfaces get `serial-<mac>`, BMC interfaces stay IP-named), or `mac_address` (each interface's own MAC, e.g. `0a-1b-2c-3d-4e-5f`). Only `fun` leaves existing hostnames unchanged -- it keeps any real name, whether IP-, serial-, or MAC-derived, so after a switch fun names appear only on newly named interfaces; the others re-derive, so switching to one progressively renames interfaces as they reconcile. Junk placeholder serials (e.g. `To Be Filled By O.E.M.`) fall back to the IP name, and `serial_number` errors on duplicate serials rather than assigning a substitute name. |
| `dpu_network_monitor_pinger_type` | `Option<String>` | — | `networking` | Pinger implementation type (e.g., `"OobNetBind"`) for DPU link health checks. |
| `tls` | `Option<TlsConfig>` | — | `server` | TLS certificate/key paths (see [TlsConfig](#tlsconfig)). |
| `listen_mode` | `ListenMode` | `Tls` | `server` | Transport mode: `plaintext_http1`, `plaintext_http2`, or `tls`. |
| `auth` | `Option<AuthConfig>` | — | `server` | Authentication/authorization settings (see [AuthConfig](#authconfig)). |
| `pools` | `Option<HashMap<String, ResourcePoolConfig>>` | — | `networking` | Resource pools that allocate IPs, VNIs, etc. Legacy seed source; prefer `pools` in `initial_objects_file`. Each pool accepts optional `backend` and `remote_pool` selectors (see [ResourcePoolConfig](#resourcepoolconfig)). |
| `resource_pool_backends` | `HashMap<String, ResourcePoolBackendConfig>` | `{}` | `networking` | Named allocator definitions (see [ResourcePoolBackendConfig](#resourcepoolbackendconfig)). New pools default to Integrated. A pool selects a named allocator through its `backend` field. |
| `networks` | `Option<HashMap<String, NetworkDefinition>>` | — | `networking` | Networks to create at startup. Alternative: `CreateNetworkSegment` gRPC. `NetworkDefinition` supports IPv4-only, IPv6-only, and dual-stack segments with optional `prefix_v6` and `dhcpv6_link_address`. NICo saves the complete initial definition when it creates a segment. Later configuration edits do not update the existing segment or its saved definition. Refer to [Initial Network Configuration](../../../../docs/provisioning/ip-and-network-configuration.md#initial-network-configuration) for all prefix combinations, gateway requirements, examples, and compatibility. |
| `dpu_ipmi_tool_impl` | `Option<String>` | — | `machines` | IPMI tool implementation for DPU power control (`"prod"` or `"fake"`). |
| `dpu_ipmi_reboot_attempts` | `Option<u32>` | omitted (`3` attempts) | `machines` | IPMI subprocess attempts per command for legacy DPU and host resets and BMC cold resets. A chassis-reset fallback has its own attempt budget. `0` makes no attempt and returns an error. Queued ordinary instance reboots use one attempt independently of this setting. |
| `bmc_session_lockout_threshold` | `u32` | `3` | `security` | Consecutive BMC HTTP 401/403 responses before session-token login attempts stop for that BMC. |
| `bmc_max_sessions_per_caller` | `usize` | `4` | `security` | Cap on outstanding Redfish sessions per calling service identity per BMC; a `GetBmcCredentials` mint past the cap revokes that caller's oldest sessions. Values below 1 are treated as 1. |
| `bmc_proxy` | `Option<BmcProxyConfig>` | — | `security` | Routes this instance's ordinary BMC Redfish traffic — including established-endpoint credentialed exploration — through nico-bmc-proxy. Credential setup and rotation, session minting, exploration's anonymous vendor probes, and component-manager compute-tray power control (explicit per-endpoint credentials) always stay direct. |
| `ib_fabrics` | `HashMap<String, IbFabricDefinition>` | `{}` | `hardware` | InfiniBand fabrics managed by the site. When `ib_config.enabled = true`, v2.4 accepts at most one fabric, named `default`. Each fabric accepts optional `backend` and `remote_pool` selectors with the [ResourcePoolConfig](#resourcepoolconfig) rules, using `ib_fabrics.<fabric>.pkey` as its logical pool name. The optional `auth` setting selects `"client_certificate"` or `"token"`; omission preserves credential-based selection. An `auth` change needs a Core restart. When InfiniBand management is disabled, selectors are still validated, but fabric configuration alone creates no PKey binding; existing pool inventory can still receive a missing binding. |
| `initial_domain_name` | `Option<String>` | — | `machines` | Domain to create if none exist. Most sites use a single domain. Also the default NMX-C TLS authority; see [NvLinkConfig](#nvlinkconfig). |
| `initial_dpu_agent_upgrade_policy` | `Option<AgentUpgradePolicyChoice>` | — | `machines` | Policy for nico-dpu-agent upgrades. Also settable via `nico-admin-cli`. |
| `max_concurrent_machine_updates` | `Option<i32>` | — | `machines` | **Deprecated.** Use `machine_updater` instead. |
| `machine_update_run_interval` | `Option<u64>` | — | `machines` | Interval (seconds) at which the machine update manager checks for updates. |
| `retained_boot_interface_window` | `Option<Duration>` | — | `machines` | How long a retained boot interface pair (`retained_boot_interfaces` table) stays applicable after its `machine_interfaces` row was deleted. Unset retains forever; set a window (e.g. `30d`) so a MAC reappearing on different hardware doesn't inherit an obsolete Redfish interface id. |
| `bf4_host_pf_alignment_enabled` | `bool` | `false` | `machines` | Enables BF4 live host PF acquisition, registration admission and initial PF repair, plus the associated boot-selection, report-ID refresh, BMC adoption and static-address versioning changes. Read at Core startup and propagated to DPF-managed agents as `bf4HostPfAlignmentEnabled`; agent configuration is read at process startup. `CARBIDE_API_BF4_HOST_PF_ALIGNMENT_ENABLED` overrides site TOML, base TOML and the default. PF repair remains limited to ingestion and re-ingestion; Ready and allocated hosts retain their PF associations. See [BF4 Host PF Initialization](#bf4-host-pf-initialization). |
| `dpu_host_pf_pci_controller_id` | `u8` | `1` | `machines` | BF4 host-visible PF 0 controller (0–255), applied when `bf4_host_pf_alignment_enabled = true` and looked up independently in each DPU agent's inventory. Read at API startup. `CARBIDE_API_DPU_HOST_PF_PCI_CONTROLLER_ID` overrides site TOML, which overrides base TOML. If all sources omit the setting, the default is `1`. Changes require an API restart and coordinated DPF maintenance. Scoped BF4 PF/VF ServiceInterfaces select this controller. Unscoped ServiceInterfaces omit the controller selector. When DPF and alignment are enabled, non-1 overrides require `dpf.deployment_scoped_service_interfaces = true`. With alignment enabled, BF4 intercept topology must select this controller and PF 0. |
| `site_explorer` | `SiteExplorerConfig` | *(see below)* | `hardware` | SiteExplorer hardware discovery settings (see [SiteExplorerConfig](#siteexplorerconfig)). |
| `bmc_driver_rules` | `Vec<BmcDriverRule>` | `[]` | `hardware` | Site rules that pick BMC drivers for hardware the compiled rules get wrong. Each rule has an `id`, `matchers` on the BMC's identity (all must match, none matches every BMC), and `selections` mapping capabilities such as `power` or `boot_order` to `unsupported`, `standard`, or a compiled driver id. A configured rule outranks every compiled rule for the capabilities it sets, and capabilities it leaves out keep their compiled choice. `nico-admin-cli site-explorer drivers <BMC_IP>` shows the identity to match on and which rule chose each driver. Startup fails on an invalid rule, such as an unknown driver id. Read at startup. A change needs a restart. Full format in [BmcDriverRule](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#bmcdriverrule--bmc_driver_rules). |
| `bmc_backend` | `BmcBackend` | `drivers` | `hardware` | Client for BMC operations that have moved to the driver system: `drivers` or the deprecated `libredfish`. Operations that have not moved use libredfish under either value. With `drivers`, a moved operation selects its drivers from the BMC's explored endpoint using `bmc_driver_rules` over the compiled rules, so it fails for a BMC without an explored endpoint or whose exploration has not recorded its service root. Its Redfish requests authenticate with the BMC's stored root credentials and go through nico-bmc-proxy when `bmc_proxy` is enabled, which cannot reach a BMC on a Redfish port other than 443. Component-manager compute-tray operations instead authenticate with each tray's own credentials and never go through nico-bmc-proxy. IPMI fallbacks dial the BMC without nico-bmc-proxy under either value. Read at startup. A change needs a restart. |
| `vpc_peering_policy` | `Option<VpcPeeringPolicy>` | — | `networking` | VPC peering creation policy. `exclusive` admits capability-compatible pairs, while `none` or omission disables creation. The deprecated `mixed` value logs a startup warning and behaves as `exclusive`. ETV/FNN requests always return `InvalidArgument`. |
| `vpc_peering_policy_on_existing` | `Option<VpcPeeringPolicy>` | — | `networking` | Activation policy for stored VPC peerings. Omission falls back to `vpc_peering_policy`. `exclusive` enables the virtualization-specific mechanism only for compatible pairs: ETV emits peer-prefix ACL permits, while FNN imports peer-VNI route targets. `none` disables both mechanisms. The deprecated `mixed` value logs a startup warning and behaves as `exclusive`. |
| `attestation_enabled` | `bool` | `false` | `security` | Enables TPM-based machine attestation (adds `Measuring` state before `Ready`). |
| `bmc_rotation_enabled` | `bool` | `false` | `security` | Site-wide kill-switch for passive BMC credential rotation. When `false` (default), a Ready host never auto-enters `RotatingBmc`; the force-converge escape hatch bypasses it. |
| `uefi_rotation_enabled` | `bool` | `false` | `security` | Site-wide kill-switch for passive UEFI credential rotation (host and DPU). When `false` (default), a Ready host never auto-enters `RotatingHostUefi` nor drives its DPUs into `RotatingDpuUefi`; the per-machine force-converge escape hatch bypasses it. |
| `nic_lockdown_ikm_rotation_enabled` | `bool` | `false` | `security` | Site-wide kill-switch for NIC lockdown IKM rotation. When `false` (default), the SuperNIC lock/unlock flow keeps deriving keys from each card's current tracked IKM version, so a staged `RotateCredential(lockdown_ikm)` bumps the site-wide target without migrating any card. When `true`, the assignment-cycle lock derives from the staged site-wide target, so cards migrate to the new IKM as tenants cycle. Unlock always derives from the version a card is actually locked under regardless of this flag, so flipping it off never bricks an already-migrated card. |
| `bmc_factory_reset_on_instance_termination_enabled` | `bool` | `false` | `security` | Site-wide opt-in for factory-resetting the host BMC during tenant release. When `false` (default), tenant release proceeds directly to `PowerCycle`; when `true`, the release flow factory-resets the BMC, waits for it to return, restores the device's previous per-device credential, then continues with the existing power-cycle / boot-order repair. |
| `tpm_required` | `bool` | `true` | `security` | Require TPM module for machine registration. **Testing only** when `false`. |
| `machine_state_controller` | `MachineStateControllerConfig` | *(see below)* | `machines` | Machine state controller timing (see [MachineStateControllerConfig](#machinestatecontrollerconfig)). |
| `network_segment_state_controller` | `NetworkSegmentStateControllerConfig` | *(see below)* | `networking` | Network segment state controller timing. |
| `vpc_prefix_state_controller` | `VpcPrefixStateControllerConfig` | *(see below)* | `networking` | VPC prefix state controller timing. |
| `extension_service_state_controller` | `ExtensionServiceStateControllerConfig` | *(see below)* | `machines` | DPU extension service state controller timing. |
| `ib_partition_state_controller` | `IbPartitionStateControllerConfig` | *(see below)* | `hardware` | IB partition state controller timing. |
| `dpa_interface_state_controller` | `DpaInterfaceStateControllerConfig` | *(see below)* | `networking` | DPA interface state controller timing. |
| `rack_state_controller` | `RackStateControllerConfig` | *(see below)* | `hardware` | Rack state controller timing, optional automatic rack firmware and switch NVOS updates, and primary-switch mTLS service selection. |
| `managed_domain` | `bool` | `true` | `hardware` | Create a default NVLink Domain for eligible expected rack groups. The nico-api Helm chart renders it from `managedDomain`, which defaults to `true`. Changes require a Core restart. See [NVLink Domain controller settings](#nvlinkdomainstatecontrollerconfig). |
| `nvlink_domain_state_controller` | `NvLinkDomainStateControllerConfig` | *(see below)* | `hardware` | NVLink Domain state controller timing, configured independently of the Rack controller. |
| `power_shelf_state_controller` | `PowerShelfStateControllerConfig` | *(see below)* | `hardware` | Power shelf state controller timing and optional rack firmware reprovisioning. |
| `switch_state_controller` | `SwitchStateControllerConfig` | *(see below)* | `hardware` | Switch state controller timing and per-switch mTLS service selection. |
| `spdm_state_controller` | `SpdmStateControllerConfig` | *(see below)* | `security` | SPDM state controller timing and cancellation timeout (see [SpdmStateControllerConfig](#spdmstatecontrollerconfig)). |
| `host_models` | `HashMap<String, Firmware>` | `{}` | `machines` | Maps host model identifiers to firmware definitions. |
| `firmware_global` | `FirmwareGlobal` | *(see below)* | `machines` | Global firmware update settings (see [FirmwareGlobal](#firmwareglobal)). |
| `machine_updater` | `MachineUpdater` | *(see below)* | `machines` | Machine update policies (see [MachineUpdater](#machineupdater)). |
| `max_find_by_ids` | `u32` | `100` | `server` | Maximum number of IDs accepted by `find_*_by_ids` APIs and card selections accepted by `SetMachineNicFirmwareConfig`. Also caps the record count for paged `Find*HealthHistories` requests. |
| `network_security_group` | `NetworkSecurityGroupConfig` | *(see below)* | `networking` | NSG settings (see [NetworkSecurityGroupConfig](#networksecuritygroupconfig)). |
| `min_dpu_functioning_links` | `Option<u32>` | unset (effective value `2`) | `machines` | Controls DPU ToR BGP health checks. Refer to [DPU ToR Uplink Health](../../../../docs/dpu-management/dpu_configuration.md#dpu-tor-uplink-health) for values and lifecycle effects. |
| `host_health` | `HostHealthConfig` | *(default)* | `machines` | Host health monitoring thresholds for hardware health and DPU agent compliance. |
| `observability` | `ObservabilityConfig` | *(default)* | `integrations` | Observability settings shared across all state controllers (see [ObservabilityConfig](#observabilityconfig)). |
| `internet_l3_vni` | `u32` | `100001` | `networking` | Network infrastructure-provided L3 VNI for FNN VPC Internet connectivity. Combined with `datacenter_asn` for route-target. |
| `measured_boot_collector` | `MeasuredBootMetricsCollectorConfig` | *(see below)* | `security` | Measured boot metrics exporter (see [MeasuredBootMetricsCollectorConfig](#measuredbootmetricscollectorconfig)). |
| `machine_validation_config` | `MachineValidationConfig` | *(see below)* | `machines` | Machine validation tests (see [MachineValidationConfig](#machinevalidationconfig)). |
| `machine_identity` | `MachineIdentityConfig` | *(see below)* | `security` | SPIFFE JWT-SVID machine identity (see [MachineIdentityConfig](#machineidentityconfig)). |
| `bypass_rbac` | `bool` | `false` | `server` | Disables RBAC enforcement. **Testing/dev only.** |
| `dpu_config` | `DpuConfig` | *(see below)* | `machines` | DPU firmware and provisioning (see [DpuConfig](#dpuconfig)). |
| `fnn` | `Option<FnnConfig>` | — | `networking` | FNN L3 VNI overlay networking (see [FnnConfig](#fnnconfig)). |
| `bom_validation` | `BomValidationConfig` | *(see below)* | `machines` | BOM/SKU validation (see [BomValidationConfig](#bomvalidationconfig)). |
| `bios_profiles` | `BiosProfileVendor` | *(default)* | `machines` | BIOS profiles by vendor/model for Redfish BIOS management. |
| `selected_profile` | `BiosProfileType` | *(default)* | `machines` | Default BIOS profile type applied to machines. |
| `ewethers_config` | `Option<EwEthersConfig>` | — | `networking` | Cluster Interconnect (east-west Ethernet) config (see [EwEthersConfig](#ewethersconfig)). Accepts the legacy `dpa_config` section name; legacy inline `mqtt_endpoint`, `mqtt_broker_port`, `hb_interval`, and `auth` keys are migrated into `svpc` at load time with a deprecation warning. |
| `dsx_exchange_event_bus` | `Option<DsxExchangeEventBusConfig>` | — | `integrations` | MQTT event bus for managed-host state publishing plus BMS metadata subscription and rack/isolation/heartbeat publishing (see [DsxExchangeEventBusConfig](#dsxexchangeeventbusconfig)). |
| `datacenter_asn` | `u32` | `11414` | `networking` | Datacenter ASN used by FNN for DC-specific route targets. |
| `nvlink_config` | `Option<NvLinkConfig>` | — | `hardware` | NvLink partitioning via NMX-C (see [NvLinkConfig](#nvlinkconfig)). |
| `power_manager_options` | `PowerManagerOptions` | *(see below)* | `hardware` | Power management timing (see [PowerManagerOptions](#powermanageroptions)). |
| `sitename` | `Option<String>` | — | `server` | Human-readable site name exposed to tenants via FMDS. |
| `auto_machine_repair_plugin` | `AutoMachineRepairPluginConfig` | *(default)* | `machines` | Auto-repair configuration for failed machines. |
| `vmaas_config` | `Option<VmaasConfig>` | — | `integrations` | VMaaS configuration for VM system integration (see [VmaasConfig](#vmaasconfig)). |
| `mlxconfig_profiles` | `Option<HashMap<String, MlxConfigProfile>>` | — | `machines` | Named Mellanox NIC register configuration profiles for superNIC firmware flashing. TOML key: `mlx-config-profiles`. |
| `rms` | `RmsConfig` | *(see below)* | `hardware` | Rack Manager Service configuration for API connectivity and mTLS (see [RmsConfig](#rmsconfig)). |
| `rack_profiles` | `RackProfileConfig` | *(default)* | `hardware` | Rack profile definitions referenced by expected racks. |
| `spdm` | `SpdmConfig` | *(see below)* | `security` | SPDM hardware attestation (see [SpdmConfig](#spdmconfig)). |
| `bgp_leaf_session_password` | `Option<BgpLeafSessionPassword>` | — | `networking` | Selects the credential source for leaf-facing BGP session passwords returned to agents in managed host network config. Supported value: `site_wide`. |
| `site_global_vpc_vni` | `Option<u32>` | — | `networking` | Forces all VRFs to share a single VNI (Cumulus Linux route-leaking workaround). Limits DPU to one VRF. |
| `dpf` | `DpfConfig` | *(see below)* | `machines` | DPF (DPU Platform Framework) Kubernetes deployment (see [DpfConfig](#dpfconfig)). |
| `x86_pxe_boot_url_override` | `Option<String>` | — | `machines` | Override PXE boot URL for x86 machines. |
| `arm_pxe_boot_url_override` | `Option<String>` | — | `machines` | Override PXE boot URL for ARM machines. |
| `pxe_public_base_url` | `String` | `http://carbide-pxe.forge:8080` | `machines` | Canonical PXE base URL. |
| `nico_pxe_service_url` | `Option<String>` | — | `machines` | Optional site-wide PXE service URL sent unchanged to DPU agents. Omission supplies no URL; empty strings remain present. Restart nico-api after changing it. Leave unset until [DPU DHCP delivery and advertisement](https://github.com/dsx-ai-factory/infra-controller/issues/9424) are supported. |
| `set_http_boot_uri_for_vendors` | `Vec<BMCVendor>` | `[]` | `machines` | Vendors for which the state controller pins the UEFI HTTP boot URL on the BMC via Redfish `HttpBootUri`. Empty = all machines rely on nico-dhcp option 67 for the URL. |
| `compute_allocation_enforcement` | `ComputeAllocationEnforcement` | `WarnOnly` | `machines` | Controls enforcement of compute allocations on new instance requests. |
| `supernic_firmware_profiles` | nested `HashMap` | `{}` | `machines` | SuperNIC firmware profiles keyed by `part_number` then `PSID`. |
| `component_manager` | `Option<ComponentManagerConfig>` | — | `hardware` | Component manager for NvLink switches and power shelves. |
| `vpcs` | `Option<HashMap<String, VpcDefinition>>` | — | `networking` | VPCs to create at startup (see [VpcDefinition](#vpcdefinition)). Use the `CreateVpc` gRPC to create them later instead. |
| `allow_bmc_basic_auth_fallback` | `bool` | `false` | `security` | When `true`, `GetBmcCredentials` may return `UsernamePassword` credentials for BMCs whose Redfish ServiceRoot does not expose `SessionService`. When `false`, such BMCs surface a `NoSessionService` error and no basic-auth fallback is performed. |
| `oem_manager_profiles` | `BiosProfileVendor` | `{}` | `machines` | Vendor-specific iDRAC/BMC manager attributes applied during machine setup, before BMC lockdown. Keyed by vendor → model → profile → attribute name; targets the manager OEM attributes endpoint (e.g. Dell `DellAttributes`), as opposed to `bios_profiles` which targets BIOS settings. Model names are normalized to lowercase with underscores (e.g. `"PowerEdge R760"` → `"poweredge_r760"`). |
| `external_api_url` | `Option<String>` | — | `server` | Alternate API URL for external hosts that cannot resolve the internal name, e.g. `https://carbide-stack-api.corp.example.com`. Handed to interfaces on the static-assignments subnet; unset means external hosts get the internal `api_url`. |
| `external_pxe_url` | `Option<String>` | — | `machines` | Alternate PXE URL for external hosts. Used for cloud-init and root CA retrieval on the static-assignments segment; same rules as `external_api_url`. |
| `external_static_pxe_url` | `Option<String>` | — | `machines` | Alternate static PXE URL for kernel/blob downloads on the static-assignments segment. Falls back to `external_pxe_url`. |
| `default_tenant_routing_profile_type` | `String` | `EXTERNAL` | `networking` | The default routing profile used when a tenant is created. |
| `initial_objects_file` | `Option<PathBuf>` | — | `server` | Path to the `initial_objects.toml` file for seeding the database. |
| `enable_admin_ui` | `bool` | `true` | `server` | Whether to serve the admin web UI (the HTML pages under `/admin`). Set to `false` to run only the gRPC API; the gRPC service is unaffected either way. |
| `web_ui` | `WebUiConfig` | *(default)* | `server` | Admin web UI links (see [WebUiConfig](#webuiconfig)). |
| `log_history` | `LogHistoryConfig` | *(default)* | `integrations` | In-memory log history for the admin web live log viewer at `/admin/logs` (see [LogHistoryConfig](#loghistoryconfig)). |
| `tracing` | `TracingConfig` | *(default)* | `integrations` | OTLP trace export settings (see [TracingConfig](#tracingconfig)). |
| `secrets` | `Option<SecretsConfig>` | — | `security` | Secrets backend configuration. When present, the credential reader chain and write target are operator-configured (see [SecretsConfig](#secretsconfig)). |
| `credentials` | `CredentialsConfig` | *(default)* | `security` | Operator-managed static credential sources and the UFM read/mutation policy (see [CredentialsConfig](#credentialsconfig)). The config stores source locations, not credential values. |
| `dhcp_lease_expiry_handling` | `bool` | `false` | `networking` | Enables IP cleanup when a DHCP lease expires. |
| `certificates` | `CertificatesConfig` | *(default)* | `security` | Certificate vending backend, selected independently of the credential store; the default shares the credential Vault (see [CertificatesConfig](#certificatesconfig)). |
| `allow_insecure_discovery` | `bool` | `false` | `machines` | Allows machines to submit discovery without enforcing the request comes from the expected IP address. Needed for *Integration tests only*, should otherwise not be used. |
| `scout_boot_interface_correction_enabled` | `bool` | `false` | `machines` | Controls whether NICo may reconcile a networking-primary selection recorded as `RedfishChassisId` or `RedfishSerialNumber` after ordering DPU-attached Admin interfaces by the `domain:bus:device.function` PCI addresses in scout's `HardwareInfo`. The setting is read at startup. NICo records available comparisons in structured logs and `carbide_scout_pci_evaluations_total` regardless of this setting. When `false`, it does not change the selection. When `true` with `bf4_host_pf_alignment_enabled = false`, reconciliation uses boot provenance and updates networking and boot selection together. When both settings are `true`, the following independent networking and boot policy applies. Networking reconciliation uses the independently stored primary selection. If an old writer left primary provenance absent, only `RedfishChassisId` or `RedfishSerialNumber` boot provenance matching the current owned DPU-backed primary supplies compatibility evidence; Operator, ExpectedMachine, missing, and differing-MAC boot choices do not. Reconciliation requires at least two eligible interfaces, an existing desired boot MAC matching one of them, a complete and unique candidate, `ManagedHostState::Ready` or `ManagedHostState::HostInit` with `MachineState::Discovered`, no `Instance` or primary interface prediction, and no conflicting or integrated-NIC primary. Reconciliation records networking provenance as `ScoutReportPci`, including when the selected MAC is already primary. It sets desired boot selection with boot provenance `ScoutReportPci` only when boot provenance is recorded as `RedfishChassisId` or `RedfishSerialNumber`. Other boot sources retain the desired target, boot source, and boot decision time. Networking or desired-target changes enqueue the state handler when required. Attribution-only updates do not open a boot generation or enqueue work. When boot configuration is pending, a `Ready` host enters `BootConfiguring`; `HostInit` completes its reboot handshake first. |
| `maintenance_end_boot_config_recheck_enabled` | `bool` | `false` | `machines` | When `true`, ending maintenance on a host checks its BIOS and boot configuration again before it can be allocated. An unassigned `Ready` host enters `BootConfiguring`. A host that is already correct passes without a BIOS write, boot order change or reboot. |
| `disable_host_nic_option_rom` | `bool` | `false` | `machines` | When `true`, Scout disables the UEFI expansion ROM (`EXP_ROM_UEFI_x86_ENABLE` or `EXP_ROM_UEFI_ARM_ENABLE`, matching the host CPU) on the host's non-DPU InfiniBand cards each time discovery or cleanup resets them, so the cards stop offering UEFI network boot ahead of the DPU. The change takes effect when the card firmware next restarts. Supermicro and Lenovo GB300 trays, identified by the `supermicro-gb300` and `lenovo-gb300` BMC driver rules, are left unchanged, as are hosts whose BMC exploration report lacks the service-root vendor, system manufacturer, or a chassis model those rules match. Rediscovery after a NIC firmware update does not reset the cards and leaves the ROM unchanged. When `false`, the ROM stays at the value `mlxconfig reset` restores. |
| `node_auth` | `NodeAuthConfig` | *(default)* | `security` | How Scout and the DPU-agent authenticate: bearer JWTs, machine mTLS client certificates, or both during a migration (see [NodeAuthConfig](#nodeauthconfig)). |
| `ssh_console_url` | `Option<Url>` | — | `machines` | HTTPS URL to the ssh-console service. Used for live streaming of BMC logs via the `StreamConsoleLogs` gRPC, and the admin-ui's Console Logs page for each machine. |
| `shutdown_timeout` | `Duration` | `60s` | `server` | How long to wait for the nico-api server to shut down gracefully before forcing background tasks to abort. |
| `panic_on_early_task_return` | `bool` | `false` | `server` | Intended for integration testing: Whether to panic if a background task (for instance, state controllers, site-explorer) finishes early before we've shut down. Not recommended for production. |

---

### Component Manager RMS Node Descriptors

When `[component_manager]` uses RMS backends, NICo builds RMS node descriptors
from rack profiles. Each descriptor contains three attributes:

- Role from the component-manager operation: `compute`, `switch`, or
  `power_shelf`.
- Product family from `product_family`, which must be non-empty for RMS-backed
  operations. NICo passes other non-empty product-family identifiers to RMS
  without a local hardware mapping.
- Vendor from `rack_capabilities.<role>.vendor` for each role using an RMS
  backend.

NICo always sends these attributes in descriptor-based RMS requests. For exact
role, vendor, and product-family combinations represented by the current RMS
`NodeType` enum, NICo also sends that enum and legacy firmware-filter entries
for compatibility with older RMS servers. Other combinations leave `NodeType`
unset and require RMS support for `NodeDescriptor`. This best-effort legacy
mapping does not participate in startup validation. In particular, VRNVL72
power shelves use their configured VRNVL72 descriptor because no matching
legacy `NodeType` exists.

NICo validates configured rack profiles at startup when any component-manager
backend is set to `rms`. The component-manager backend fields default to `rms`,
so deployments that only want one RMS role must explicitly set the other backend
fields to non-RMS values. Startup validation checks the product family and only
the vendor fields for enabled RMS roles. For example, if only
`power_shelf_backend = "rms"` after the other backend fields are set to non-RMS
values, then only `rack_capabilities.power_shelf.vendor` is required as a vendor
field.

NICo trims outer whitespace from `product_family` and vendor values and requires
both to be non-empty. It does not validate either value against a fixed list.
RMS determines whether each role/vendor/product-family combination is supported
when a request is made. Refer to the
[Hardware Compatibility List](https://docs.nvidia.com/rms/documentation/reference/hardware-compatibility-list)
as a compatibility reference. The list includes hardware under development, and
inclusion does not imply qualification, certification, or support. Confirm
support for each combination against the deployed RMS release.

For product families other than `gb200` and `gb300`, the `GetRackProfile`
`product_family` enum is `UNSPECIFIED`. The configured string remains available
to descriptor-based RMS operations.

Each `rack_capabilities.<role>` section requires a `count` field regardless
of which backends are set to `rms`. Counts describe expected inventory for
missing-component health alerts. Only the switch count gates ingestion:
`Created` waits for that many registered switches and `Discovering` waits for
that many ready switches. Compute and power shelf counts and readiness do not
gate these transitions. See the [rack state machine](../../../../docs/architecture/state_machines/rackstatemachine.md#discovering-r_discovering)
for shipped defaults and transition details.

The examples below only show the component-manager and rack-profile fields.
Configure `[rms]` separately when NICo needs to call RMS.
The `nsm` and `psm` backend values require externally managed services; the
NICo deployment charts do not install NSM or PSM.

Example: GB200 rack where all component-manager roles use RMS:

```toml
[component_manager]
compute_tray_backend = "rms"
nv_switch_backend = "rms"
power_shelf_backend = "rms"

[rack_profiles.NVL72]
product_family = "gb200"
rack_hardware_topology = "gb200_nvl72r1_c2g4_topology"

[rack_profiles.NVL72.firmware_object]
url = "https://firmware.example.com/objects/nvl72.json"
fetch_timeout = "30s"
access_token_credential = "nvl72-artifacts"

[rack_profiles.NVL72.rack_capabilities.compute]
vendor = "NVIDIA"
count = 18

[rack_profiles.NVL72.rack_capabilities.switch]
vendor = "NVIDIA"
count = 9

[rack_profiles.NVL72.rack_capabilities.power_shelf]
vendor = "LiteOn"
count = 8
```

`firmware_object` supplies the SOT JSON for automatic rack firmware and switch
NVOS image updates and for automatic compute-tray firmware updates during
pre-ingestion. When `firmware_object` is configured for a profile with switches,
the document must include an NVOS image whose firmware type matches
`rack_hardware_class`. NICo requests `prod` when `rack_hardware_class` is
omitted. RMS records an asynchronous update failure when the document does not
contain the required image. If `firmware_object` is omitted, NICo skips
automatic rack maintenance phases and the compute-tray pre-ingestion update. An
explicit maintenance request can supply a firmware object instead. If no
firmware object is available while a selected switch is in
`WaitingForNVOSUpgrade` for a reprovision request whose initiator is
`rack-{rack_id}`, the rack transitions to `Error` instead of skipping the NVOS
phase. Rack-scale RMS firmware requests with an omitted, null, empty, or
whitespace-only version resolve this source before dispatch and fail when the
profile has no `firmware_object`. `fetch_timeout` defaults to `30s`.

`access_token_credential` optionally names a credential that contains a
firmware artifact access token. NICo reads the secret when compute-tray
pre-ingestion starts. When the field is omitted, NICo sends the RMS no-auth
sentinel.

Example: GB300 rack with NVIDIA compute trays and Delta power shelves:

```toml
[component_manager]
compute_tray_backend = "rms"
nv_switch_backend = "rms"
power_shelf_backend = "rms"

[rack_profiles.NVL72_GB300]
product_family = "gb300"
rack_hardware_topology = "gb300_nvl72r1_c2g4_topology"

[rack_profiles.NVL72_GB300.rack_capabilities.compute]
vendor = "NVIDIA"
count = 18

[rack_profiles.NVL72_GB300.rack_capabilities.switch]
vendor = "nvidia"
count = 9

[rack_profiles.NVL72_GB300.rack_capabilities.power_shelf]
vendor = "delta"
count = 6
```

Example: only the component-manager power shelf backend uses RMS. The compute
and switch component-manager backends are explicitly set to non-RMS values, so
component-manager startup validation only requires the power shelf vendor field:

```toml
[component_manager]
compute_tray_backend = "core"
nv_switch_backend = "nsm"
power_shelf_backend = "rms"

[component_manager.nsm]
url = "http://nsm.example.internal:50052"

[rack_profiles.NVL72_POWER]
product_family = "gb200"
rack_hardware_topology = "gb200_nvl72r1_c2g4_topology"

[rack_profiles.NVL72_POWER.rack_capabilities.compute]
count = 18

[rack_profiles.NVL72_POWER.rack_capabilities.switch]
count = 9

[rack_profiles.NVL72_POWER.rack_capabilities.power_shelf]
vendor = "Lite-On"
count = 8
```

Each rack that uses an RMS-backed operation must have a `rack_profile_id`
matching a key under `[rack_profiles]`. Startup validation does not scan
existing rack database rows, so missing or unknown per-rack profile IDs are
still checked when an RMS operation runs.

The separate site-explorer machine-ingestion RMS slot/tray lookup also uses the
rack profile to build a compute node descriptor. If that path is enabled for
machines with rack IDs, the profile also needs compute product-family and vendor
data even when `compute_tray_backend` is not `rms`.

NICo accepts non-empty product-family strings. RMS evaluates descriptor support
when an operation runs. The optional `rack_hardware_topology` field remains
available for topology-specific flows.

---

## Sub-Structs

### `WebUiConfig`

These settings control the Tools section and Logs links in the admin web UI.
Both are hidden by default. Settings are read at startup, so changes require a
restart.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `sidebar_tools` | `Vec<ToolLink>` | `[]` | Links shown in the Tools section, in list order. Each entry needs a unique `name`, a `display_name`, and an absolute HTTP or HTTPS `url`. An empty list hides the section. Duplicate names or invalid URLs prevent startup. |
| `logs_link_template` | `String` | `""` | URL template for Logs links on machine and endpoint detail pages. `{search}` is replaced with the machine ID or BMC IP. An empty string hides the link. |

```toml
[web_ui]
logs_link_template = "https://logs.example.com/?query={search}"

[[web_ui.sidebar_tools]]
name = "grafana"
display_name = "Grafana"
url = "https://grafana.example.com"
```

The deprecated top-level fields `web_ui_sidebar_tools` and
`web_ui_logs_link_template` still work, and startup logs a warning for each one.
If a config sets both forms, the `[web_ui]` value is used. See
[issue #4994](https://github.com/dsx-ai-factory/infra-controller/issues/4994).

### `BmcProxyConfig` — `bmc_proxy`

Routes `nico-api` BMC Redfish traffic through `nico-bmc-proxy`. The proxy
authenticates upstream itself, so clients from the proxied pools carry no BMC
credentials.

The proxied pools handle:

- Machine-lifecycle Redfish traffic.
- Credentialed exploration for endpoints with established stored root
  credentials. The proxy resolves the same per-BMC credential key.

Some traffic remains on the direct pools:

- Every exploration cycle starts with a direct anonymous service-root probe
  because vendor detection has no proxy path.
- The power-shelf vendor fallback authenticates directly.
- Component-manager compute-tray power control—the `core` compute-tray
  backend and standalone servers—uses explicit per-endpoint credentials.
- Credential-subject operations remain direct: first-contact exploration,
  credential setup with factory or expected credentials, BMC session minting,
  password rotation, and UEFI password management.

The proxied pool rejects explicit credentials, so a misrouted request returns
an error. The proxy presents a verifiable certificate, and connections to it
keep certificate verification enabled.

Keep these constraints in mind:

- **Precedence.** This static section is independent of the dynamic
  `site_explorer.bmc_proxy` development redirect configured by the
  `set bmc-proxy` CLI command. The proxied pool ignores the dynamic redirect,
  and the admin Redfish passthrough uses this section when both are configured.
  The dynamic redirect continues to apply to clients from the direct pools.
- **Basic authentication.** For BMCs without a `SessionService`, the proxy
  uses HTTP Basic authentication. `GetBmcCredentials` provides these
  credentials only when `allow_bmc_basic_auth_fallback` is enabled.
  Otherwise, the BMC is unreachable through the proxied pool.
- **Port.** `nico-bmc-proxy` always connects to the BMC through the standard
  HTTPS port, 443. A BMC recorded with another Redfish port returns a
  client-creation error that identifies the unsupported port.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Master switch for routing through `nico-bmc-proxy`. When `false`, traffic uses the direct pools; the independent dynamic `site_explorer.bmc_proxy` redirect remains in effect. |
| `address` | `String` | `""` | Proxy address as `host:port` or `host` (the port defaults to the BMC proxy's 1079). Required when `enabled` is true; startup fails on an enabled section with an empty `address`. |
| `client_cert` | `String` | `/var/run/secrets/spiffe.io/tls.crt` | PEM client certificate presented to the proxy's mTLS listener. |
| `client_key` | `String` | `/var/run/secrets/spiffe.io/tls.key` | PEM private key for `client_cert`. |
| `root_ca` | `String` | `/var/run/secrets/spiffe.io/ca.crt` | PEM bundle that verifies the proxy's server certificate. |

#### Certificate lifecycle

`client_cert`, `client_key`, and `root_ca` are read from disk, so certificate
rotation is picked up without a restart:

- The proxied Redfish pool and the admin passthrough client read the files at
  startup, and an unreadable file fails startup. Each rebuilds its TLS client
  from disk on the first request after a five-minute interval. A failed rebuild
  keeps the previous client in service, increments
  `carbide_api_bmc_proxy_client_reload_failures_total`, and defers the next
  attempt until another five-minute interval has passed.
- The nv-redfish proxied pool that site-explorer uses builds its client on
  first use and rebuilds it at most once per five-minute interval, off the
  request path. A failed rebuild keeps the previous client and logs a warning.
  Until a first client exists, every request retries the build and returns the
  read error.

Rotate so that the outgoing certificate stays valid for at least five minutes
after the new files are written, and alert on the reload-failure counter: a
persistent failure means proxied BMC traffic stops when the stale certificate
expires.

### `ApiAdmissionControlConfig`

Admission control places each authenticated client in its own bounded FIFO and
schedules those clients fairly within the global execution and pending-request
budgets. The default per-client limits apply to external users, SPIFFE machines,
SPIFFE services without an override, and requests without a recognized client
identity. An exact SPIFFE service override can give a trusted internal service a
different share without allowing it to exceed either global bound.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `true` | Enable fair, bounded API admission. When `false`, admission is bypassed and the other fields in this section are not validated. |
| `max_work_in_flight` | `usize` | `64` | Maximum business requests executing concurrently. When enabled, must be greater than zero and no greater than `tokio::sync::Semaphore::MAX_PERMITS`. |
| `max_pending` | `usize` | `1024` | Maximum business requests waiting for execution. When enabled, must be greater than zero and no greater than `tokio::sync::Semaphore::MAX_PERMITS`. |
| `max_work_in_flight_per_client` | `usize` | `8` | Default maximum business requests from one client that may execute concurrently. Must be greater than zero, no greater than `max_work_in_flight`, and representable as a `u32`. |
| `max_pending_per_client` | `usize` | `64` | Default hard bound on pending business requests from one client. Must be greater than zero and no greater than `max_pending`. |
| `pending_timeout` | `Duration` | `5s` | Default maximum time a client's pending request may wait for execution. Admission can reject earlier when its queue-delay estimate exceeds this value. Must be greater than zero. |
| `max_execution_time` | `Duration` | `300s` | Maximum time an admitted request may execute its handler. The default matches the Rust client's `300s` request timeout. Must cover the longest legitimate unary RPC, and must be at least twice `certificates.cert_manager.request_timeout_secs` when `use_cert_manager` or `use_cert_manager_ufm` is set. Must be greater than zero. |
| `client_idle_timeout` | `Duration` | `5m` | How long an empty, inactive client's scheduler state is cached before cleanup. Must be greater than zero. |
| `service_limits` | `BTreeMap<String, ApiAdmissionServiceLimitsConfig>` | `{}` | Per-service overrides keyed by the exact SPIFFE service identifier described below. Unlisted services use the default per-client limits. |

#### `ApiAdmissionServiceLimitsConfig`

`max_work_in_flight`, `max_pending`, and `pending_timeout` are required for each
service override. `max_execution_time` is optional and falls back to the global
`max_execution_time` when omitted.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `max_work_in_flight` | `usize` | **required** | Maximum requests from this service that may execute concurrently. Must be greater than zero, no greater than the global `max_work_in_flight`, and representable as a `u32`. |
| `max_pending` | `usize` | **required** | Hard bound on this service's pending requests. Must be greater than zero and no greater than the global `max_pending`. |
| `pending_timeout` | `Duration` | **required** | Maximum time this service's pending request may wait for execution. Admission can reject earlier when its queue-delay estimate exceeds this value. Must be greater than zero. |
| `max_execution_time` | `Duration` | *(optional)* | Overrides the global `max_execution_time` for this service. Must be greater than zero when set. |

The map key is the identifier extracted by removing one of
`auth.trust.spiffe_service_base_paths` from the certificate's SPIFFE path. For
example, a SPIFFE path `/forge-system/sa/scout` with base path
`/forge-system/sa/` has service identifier `scout`:

```toml
[api_admission_control.service_limits.scout]
max_work_in_flight = 16
max_pending = 128
pending_timeout = "5s"
```

Matching is exact and case-sensitive. Keys are not trimmed, expanded as
prefixes, or interpreted as globs. Configure `scout`, not the full SPIFFE URI
and not the rendered principal `spiffe-service-id/scout`. An override key must
contain at least one non-whitespace character. Quote a TOML key when the
extracted identifier contains characters such as `/` or `.`.

### `TlsConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `root_cafile_path` | `String` | `""` | Root CA certificate for client validation. |
| `identity_pemfile_path` | `String` | `""` | Server identity certificate PEM. |
| `identity_keyfile_path` | `String` | `""` | Server identity private key. |
| `admin_root_cafile_path` | `String` | `""` | Admin root CA for admin client validation. |

### `NodeAuthConfig`

Node (Scout / DPU-agent) authentication. Bearer tokens are off by default, so
the default is machine mTLS exactly as before. See
`docs/design/machine-identity/node-auth-jwt.md`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `false` | Accept `Authorization: Bearer` node JWTs. Nodes self-sign these with their existing mTLS client-certificate key and carry the certificate in the token's `x5c` header; the API verifies it against `[tls] root_cafile_path`. Requires a TLS listener -- the API refuses to accept bearer tokens over plaintext. |
| `mtls_enabled` | `bool` | `true` | Accept machine mTLS client certificates as node identity. Turn off only once the fleet presents bearer tokens; startup fails if this and `enabled` are both false. Scoped to machine certificates -- service and admin-CLI certificates are unaffected. Requires a TLS listener to mean anything: a plaintext `listen_mode` presents no peer certificates, so this silently authenticates nobody. |
| `max_token_ttl_sec` | `u32` | `900` | Longest accepted token lifetime, in seconds. Clients mint 300 s tokens; this caps how far a client may push `exp`. Must be greater than zero and at most 86400. |
| `fmds_use_node_tokens` | `Option<bool>` | *(unset)* | Whether DPF-deployed fmds is rendered in token mode. Unset follows `enabled`, which is what almost every site wants. Set it to `false` while `enabled` is still `true` to move fmds back to client certificates *first* -- the supported way to stage a disable, since the API stops accepting tokens the moment it restarts while fmds keeps presenting them until DPF has rolled every DaemonSet. `true` with `enabled = false` is refused at startup. |

Both mechanisms need `listen_mode = "tls"`. Bearer tokens are refused over
plaintext explicitly, at startup; machine mTLS simply has no certificates to
inspect, because a plaintext listener hands the middleware an empty peer-cert
list. The `enabled = false` + `mtls_enabled = false` lockout check therefore
guarantees a working node-auth path *only on a TLS listener* -- on plaintext,
`mtls_enabled = true` satisfies the check while authenticating nobody. No
shipped configuration selects a plaintext mode.

### `AuthConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `permissive_mode` | `bool` | — | Enable permissive authorization (dev mode). |
| `allow_machineatron_scout_stream` | `bool` | `false` | Allow the authenticated `machine-a-tron` service identity to call `ScoutStream`. Enable only in isolated simulation environments; the simulator can claim any machine ID. |
| `casbin_policy_file` | `Option<PathBuf>` | — | Path to Casbin CSV policy file. |
| `cli_certs` | `Option<AllowedCertCriteria>` | — | Additional allowed cert criteria for nico-admin-cli. |
| `trust` | `Option<TrustConfig>` | — | SPIFFE trust domain and allowed paths for client certs. |

### `ResourcePoolConfig`

Each `[pools.<name>]` table accepts the allocator selectors below alongside its
pool definition. See [IP resource pools](../../../../docs/manuals/networking/ip_resource_pools.md)
and [VNI resource pools](../../../../docs/manuals/vpc/vni_resource_pools.md) for
the definition fields. A logical pool name must contain a non-whitespace
character and cannot contain NUL. These settings are read at startup.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `backend` | `Option<String>` | Integrated | Exact name of a `resource_pool_backends` entry. Omission selects the local Integrated allocator without requiring a named entry. Unknown names fail startup. Named Integrated aliases use the same local database. |
| `remote_pool` | `Option<String>` | Logical pool name | Provider lookup name. Integrated requires an explicitly supplied value to equal the logical pool name exactly; a different value is rejected at startup. Named Integrated backends are allowed. |

The same pool schema is accepted in `initial_objects_file`. Unless
`listen_only = true`, at least one source must contain a `pools` table; an empty
table satisfies this presence check. If both sources define the same name,
their pool definitions and effective backend connection settings must match.
Both sources' selectors are validated before
merging; different Integrated backend names do not make matching definitions
conflict. For matching definitions, the backend selection from
`initial_objects_file` is used. An enabled [InfiniBand fabric](#ibfabricdefinition)
can inherit its selectors from an ordinary integer pool named `ib_fabrics.<id>.pkey`.
Existing legacy `pkey` inventory
is retained with an Integrated backend; new declarations use
`ib_fabrics.default.pkeys`, with `backend` and optional `remote_pool` selecting
a provider. If the fabric is the only source of a provider-backed PKey pool,
keep it enabled with its original ranges until Core saves the first registration
request. If startup stops before then, restore that configuration and restart.
On an authoritative restart, Core replays any pending registration or growth
request from the database. Listen-only startup uses the last accepted revision
and fails if none exists.
Entries in the legacy Core `pools` table produce deprecation warnings.

NICo saves each pool's accepted backend selection as a binding in the database.
Local inventory or a seed definition that predates bindings receives an Integrated
binding. Later starts verify each binding. Removing a pool from configuration or
freeing all its allocations preserves its binding. Switching between Integrated aliases
is allowed, but changing the allocator or remote pool name is rejected. The
original binding ID and alias remain recorded. After removing all configured
selectors for an authority, retain at least one compatible backend alias named
by its saved bindings. Retained aliases for that authority must use identical
connection settings. Use a fresh gRPC backend name for a different provider.
Editing a seed definition still
leaves an existing pool's values unchanged. Administrative growth must keep the
pool's stored value family; a pool with only a binding also rejects changes to
that family.

Before first startup, select Integrated for any pool that supplies a fixed DPU
loopback in an ExpectedMachine declaration (`lo-ip` for IPv4, `lo-ip-v6` for
IPv6). Core saves the binding before importing ExpectedMachines, so a failed
fixed-loopback import leaves the selected provider binding in place.

Before binding a new gRPC pool, Core calls `Describe` with its `remote_pool`
name to learn the issuing authority and provider pool ID. Startup fails if
the provider is unreachable or reports a different value domain. For a built-in
pool, use the type its consumer requires. For example, `vpc-vni` uses
`integer`. On restart, the provider must match the saved identity. With
`listen_only = true`, Core skips pools that exist only in configuration without
contacting their provider. Once a gRPC binding is saved, Core versions predating
[gRPC configuration support](https://github.com/dsx-ai-factory/infra-controller/issues/8566)
refuse to start, even if the pool declaration is removed.

Administrative growth accepts a bare map of pool names to `ResourcePoolDef`
tables, without the `pools` wrapper or the `backend` and `remote_pool` selectors.
A new pool created through growth receives the default Integrated binding.
Growth adds inventory to Integrated pools. For provider-backed pools, growth
extends allocation eligibility within provider inventory; it does not add
provider inventory. A growth request containing a provider-backed pool must
contain exactly one pool; including any second entry returns `FailedPrecondition`.

Startup and administrative growth check every existing pool for incompatible
values, such as integers and IP addresses under one pool name. Mixed inventory
in any pool blocks both operations, including growth of an unrelated pool.
IPv4 and IPv6 addresses may share an address pool. These checks fail before pool
writes; they do not repair inconsistent inventory automatically.

Listen-only startup also saves missing bindings for existing pools and validates
pool configuration. It does not create pools or add values from configuration,
and a pool that exists only in configuration remains unbound until authoritative
startup or an administrative growth request creates its binding.

For example, define a named Integrated backend in the nico-api configuration:

```toml
[resource_pool_backends.local]
type = "integrated"
```

Then select it for the VPC VNI pool in the file configured by
`initial_objects_file`:

```toml
[pools.vpc-vni]
type = "integer"
backend = "local"
ranges = [{ start = "10000", end = "19999" }]
```

Omitting `backend` uses the same Integrated allocator, so existing deployments
need no configuration changes. `remote_pool` is also optional and defaults to
`vpc-vni` in this example.

### `ResourcePoolBackendConfig`

TOML section: `[resource_pool_backends.<name>]`. Names must be nonempty and are
matched exactly. Unused definitions are allowed and validated at startup;
defining a backend does not contact it or read certificate or credential files.
New pools can select Integrated, gRPC, or PostgreSQL backends.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `type` | `String` | **required** | `integrated` for the local database, `postgres` for the in-process PostgreSQL provider, or `grpc` for a remote provider definition. Defining a type selects no pool. |
| `endpoint` | `Url` | Required for `grpc` | HTTP or HTTPS URL with a host. Credentials, query strings, fragments, and paths other than empty or `/` are rejected. Accepted only for `grpc`. |
| `tls` | `Option<ResourcePoolTlsConfig>` | — | Optional certificate paths for `grpc` (refer to [ResourcePoolTlsConfig](#resourcepooltlsconfig)). Accepted only for `grpc`. |
| `authority_id` | `String` | Required for `postgres` | Stable provider identity shared by pools selecting this backend. Must be nonempty and contain no NUL. Renaming the backend does not change its authority. Accepted only for `postgres`. |
| `database_url_file` | `PathBuf` | Required for `postgres` | Nonempty path to a regular file containing the runtime PostgreSQL URL, limited to 64 KiB of UTF-8 text. Symlinks are followed. Leading and trailing whitespace is ignored; unsupported URL options are rejected. Read only for selected or retained bindings. Accepted only for `postgres`. |

Initialize PostgreSQL storage with `carbide-api migrate`, supplying both
`--resource-pool-datastore=<provider-url>` and
`--resource-pool-config <inventory.toml>`. The explicit provider URL uses
schema-owner credentials; Core's `--datastore`, `DATABASE_URL`, and mounted CA
override do not select or configure this connection. SQLx URL options,
`PG*` environment defaults, and pgpass still apply. The runtime
`database_url_file` uses separate credentials for the same database, schema,
and `search_path`. Changes to backend configuration require a restart.
Multiple selected aliases for one authority must use identical backend
configurations.

For example, use a password-free URL for the migration command and supply the
schema-owner password through `PGPASSWORD` or pgpass:

```bash
carbide-api migrate --resource-pool-datastore=postgresql://pool_owner@pool-db/resource_pools \
  --resource-pool-config inventory.toml
```

Provider URLs require the `postgres` or `postgresql` scheme and reject fragments.
Accepted query keys are `host`, `hostaddr`, `port`, `dbname`, `user`, `password`,
`application_name`, `statement-cache-capacity`, `options`, and `options[<name>]`.
TLS keys are `sslmode`/`ssl-mode`, `sslrootcert`/`ssl-root-cert`/`ssl-ca`,
`sslcert`/`ssl-cert`, and `sslkey`/`ssl-key`. Other query keys are rejected.

SQLx reads pgpass files synchronously, outside the provider file-read and
connection deadlines. A stalled passfile can block startup or initialization
and delay cancellation. A password in the runtime URL file, or `PGPASSWORD`
for the migration command, avoids passfile lookup. Keep schema-owner passwords
out of command arguments. Bounded passfile handling remains part of
[PostgreSQL qualification](https://github.com/dsx-ai-factory/infra-controller/issues/8572).

The inventory file is UTF-8 TOML, limited to 4 MiB, with `authority_id` matching
the backend and a `pools` table keyed by provider pool ID. Each pool uses the
existing type, range, or prefix definition syntax; inventory ranges require
`auto_assign = true`, which is the default. An empty `[pools]` table applies
only the provider schema. The command validates the entire file before database
writes, then commits each pool independently.

The initializer can add new provider pools. Repeating identical definitions
succeeds; changing an installed pool fails without undoing earlier insertions.
Installed inventory cannot be grown or replaced through this initializer or
Core's pool definitions. Provision the full intended inventory before selecting
PostgreSQL; later administrative growth only extends allocation eligibility
within that inventory. Runtime startup neither migrates nor populates provider
inventory. Select PostgreSQL only for a new logical pool; existing bindings and
allocations cannot be moved by changing configuration. PostgreSQL statistics
are unsupported: a registered, readable pool reports `Unknown` with no counts.
Missing or unreadable registration or client state reports `Unavailable`.

### `ResourcePoolTlsConfig`

TOML section: `[resource_pool_backends.<name>.tls]`. All paths are optional;
omission and an empty table both configure no certificate files. Any configured
certificate or key requires an HTTPS endpoint. Configuration validation checks
these field combinations without opening the files.

The gRPC client reads these files on every call, including `Describe` at startup.
Each source must resolve to a regular file containing 1 byte to 256 KiB of PEM
data. Symlinked files are supported. Changed bytes cause a new connection,
including when the timestamp is unchanged. Calls already in progress can finish
on their existing connection.
Invalid replacements fail the new call without falling back to old credentials.
If a rotation happens between reading the certificate and key, that call can
fail. The next call reads both files again.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `ca_cert_file` | `Option<PathBuf>` | — | Path to a PEM CA bundle. When supplied, only this bundle is trusted; omission uses the host's native root store and fails if it has no usable roots. The bundle must contain valid certificates. |
| `client_cert_file` | `Option<PathBuf>` | — | Path to a PEM client certificate chain. Must be configured together with `client_key_file`. |
| `client_key_file` | `Option<PathBuf>` | — | Path to a PEM client private key file. Must be configured together with `client_cert_file`. |

### `IbFabricDefinition`

When InfiniBand is enabled, omitting both selectors inherits the backend and
lookup name of the ordinary `ib_fabrics.<id>.pkey` pool, if declared. When
both declarations exist and either fabric selector is explicit, the effective
backend settings and lookup names must match. With InfiniBand disabled, Core
validates the fabric selectors but skips the comparison and the fabric pool setup.

To remove the ordinary declaration while keeping a provider-backed fabric
enabled, copy its `backend` and any nondefault `remote_pool` to the fabric
before or in the same edit. Leaving both fabric selectors unset would select
Integrated and conflict with the saved provider binding.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `endpoints` | `Vec<String>` | **required** | UFM endpoint URLs. |
| `auth` | `Option<UfmAuthMode>` | — | UFM authentication mode. `"client_certificate"` uses the default SPIFFE client certificate files and reads no UFM credential. `"token"` requires a stored, nonblank UFM token. When omitted, an empty or whitespace-only password selects the client certificate, any other password is a token, and a missing credential is an error. |
| `pkeys` | `Vec<Range>` | **required** | P_Key ranges available to the fabric. |
| `backend` | `Option<String>` | Integrated unless inherited | Name of a `resource_pool_backends` entry for this fabric's P_Keys. |
| `remote_pool` | `Option<String>` | `ib_fabrics.<id>.pkey` unless inherited | Provider lookup name. Integrated requires the logical pool name. |

### `IBFabricConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enables InfiniBand fabric management. |
| `max_partition_per_tenant` | `i32` | `31` | Maximum IB partitions per tenant (1-31). |
| `allow_insecure` | `bool` | `false` | Allow insecure fabric configs that skip tenant isolation. |
| `mtu` | `IBMtu` | *(default)* | MTU for IB fabric traffic. |
| `rate_limit` | `IBRateLimit` | *(default)* | Rate limit for IB traffic. |
| `service_level` | `IBServiceLevel` | *(default)* | QoS service level for IB packets. |
| `fabric_monitor_run_interval` | `Duration` | `60s` | Interval for the IB fabric monitor. |

### `NvLinkConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enables NvLink partitioning. On a rack with running instances, the first monitor pass removes the NMX-C default partition. |
| `monitor_run_interval` | `Duration` | `60s` | NvLink monitor polling interval. Partition owners accept a couple of minutes of staleness, so a site whose passes overrun `60s` can use `120s`. |
| `nmx_c_tls_ca_cert_path` | `Option<String>` | *(see below)* | CA bundle that verifies the NMX-C server certificate over HTTPS. It is the only trust source: no system roots are loaded. |
| `nmx_c_tls_client_cert_path` | `Option<String>` | *(see below)* | Client certificate for mTLS to NMX-C. Set it together with `nmx_c_tls_client_key_path`. `nico-api` rejects a configuration with only one of these paths during configuration loading, even when `nvlink_config.enabled = false`. |
| `nmx_c_tls_client_key_path` | `Option<String>` | *(see below)* | Client private key for mTLS to NMX-C. Set it together with `nmx_c_tls_client_cert_path`. `nico-api` rejects a configuration with only one of these paths during configuration loading, even when `nvlink_config.enabled = false`. |
| `nmx_c_tls_authority` | `Option<String>` | *(see below)* | TLS server name used for SNI and certificate verification. Unset or empty uses the endpoint host, which is the switch NVOS IP. |
| `allow_insecure` | `bool` | `false` | Reach NMX-C over plain HTTP when no client certificate and key are set. With both set, NMX-C is still reached over verified HTTPS. |
| `nmx_c_endpoint_port` | `Option<u16>` | — | TCP port for NMX-C endpoints derived from switch NVOS IP. Unset uses the production NMX-C port. |
| `nmx_c_certificate_rotation` | `NmxCCertificateRotationConfig` | *(default)* | Optional expiry-driven rotation for NMX-C server certificates. |
| `partition_monitor_max_concurrent_groups` | `NonZeroUsize` | `16` | Maximum number of NMX-C machine groups (chassis or rack) reconciled concurrently per monitor iteration. Each group in flight holds one NMX-C client and at most one database connection, so this bounds the monitor's gRPC fan-out and its share of the pool. Documented range 1 to 256. Larger values are accepted with a startup warning. 0 is rejected. |
| `partition_monitor_full_check_interval` | `Duration` | `10m` | How often a machine group is fully reconciled against NMX-C even when nothing changed. Between full checks a group whose database inputs are unchanged since its last successful check, and whose instances all have their NVLink config applied, is skipped. GPU health and the `NvlinkUnhealthy` alert on a skipped group refresh at this interval. `0s` disables skipping. |
| `partition_monitor_unreachable_alert_after` | `NonZeroU32` | `3` | Consecutive partition monitor passes a rack's NMX-C must be unusable before the monitor raises the rack's `NmxcUnreachable` health alert. The first pass that reaches NMX-C clears it. Must be non-zero. |
| `switch_reachability` | `SwitchReachabilityConfig` | *(default)* | Periodic TCP reachability checks of ready switches that raise debounced `SwitchUnreachable` and `NmxtUnreachable` switch health alerts. Runs whenever `enabled` is `true` unless `switch_reachability.enabled` says otherwise. |

When `enabled` or `nmx_c_certificate_rotation.enabled` is `true`, `nico-api`
fills in unset NMX-C TLS settings at startup:

- **Client certificate, key, and authority.** When `allow_insecure` is `false`
  and none of the four `nmx_c_tls_*` keys is set, `nico-api` checks for
  `/var/run/secrets/nvswitch-client/tls.crt` and `tls.key` (the Helm chart's
  `nvSwitchTls.nicoClient` mount). If both exist, it uses them as the client
  certificate and key and sets `nmx_c_tls_authority` to
  `initial_domain_name`. Setting any `nmx_c_tls_*` key disables these three
  defaults; unset keys among them stay unset.
- **CA bundle.** When `nmx_c_tls_ca_cert_path` is unset and NMX-C is reached
  over HTTPS, `nico-api` uses `/var/run/secrets/nvswitch-client/ca.crt`, or
  else `/var/run/secrets/nico-roots/ca.crt`, whichever exists first. This
  applies regardless of the other keys.

`nico-api` logs a warning when it reaches NMX-C over HTTPS with no client
certificate under the first rule, or with no CA bundle after the second.

For the authority default to work, set `initial_domain_name`, and make it
match a DNS SAN of the certificate NMX-C presents. On switches whose server
certificate is issued by the RMS Helm chart, that SAN is RMS's
`apiServer.dnsDomain`, so set both to the same value. If `initial_domain_name`
is unset, `nmx_c_tls_authority` stays unset and each NMX-C endpoint is
verified against its own host, which for rack endpoints is the switch NVOS IP.

### `NmxCCertificateRotationConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `Option<bool>` | *(follows `nvlink_config.enabled`)* | Enables NMX-C server certificate expiry checks and rotation. Unset follows `nvlink_config.enabled`; set it to run or stop the certificate monitor independently. |
| `run_interval` | `Duration` | `1h` | Interval between checks of the certificate served by NMX-C. |
| `rotate_before_expiry` | `Duration` | `1w` | Requests rotation when the served certificate expires within this duration. Must leave enough time for the replacement certificate to be issued first. |
| `probe_timeout` | `Duration` | `10s` | Timeout for each NMX-C certificate probe operation. |

`expiry_warning_window` remains accepted as a deprecated alias for
`rotate_before_expiry`; its value now controls rotation rather than warning only.

### `SwitchReachabilityConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `Option<bool>` | *(follows `nvlink_config.enabled`)* | Runs the switch reachability monitor. Unset follows `nvlink_config.enabled`; set it to run or stop the monitor independently. |
| `run_interval` | `Duration` | `60s` | Interval between passes. Each pass probes every switch in the `ready` controller state; switches in other states and switches without an NVOS IP are not probed. |
| `unreachable_alert_after` | `NonZeroU32` | `3` | Consecutive failed checks of one service before its alert is raised on the switch. The first successful check clears it. Must be non-zero. |
| `probe_timeout` | `Duration` | `10s` | Timeout for each TCP connection attempt. |
| `nvos_port` | `u16` | `443` | Port probed on every ready switch's NVOS management address for [`SwitchUnreachable`](../../../../docs/architecture/health/health_probe_ids.md#switchunreachable). |
| `nmx_t_port` | `u16` | `9351` | TCP port probed on primary switches for [`NmxtUnreachable`](../../../../docs/architecture/health/health_probe_ids.md#nmxtunreachable). Defaults to the NMX-T management port. |
| `max_concurrent_switches` | `NonZeroUsize` | `32` | Maximum number of switches probed at the same time in one pass. Each switch in flight holds at most one open connection attempt, so this bounds the pass's sockets and timeout waiters. 0 and values above the Tokio semaphore limit are rejected. |

Upgrade note: `enabled` previously defaulted to `false`. A site that sets
`nvlink_config.enabled = true` without this key starts the certificate monitor
after upgrading, and the monitor can request `ConfigureNmxCluster` rack
maintenance when a served certificate nears expiry. Set `enabled = false` here
to keep the previous behavior.

### `SiteExplorerConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `true` | Enables hardware discovery. |
| `run_interval` | `Duration` | `120s` | Interval between exploration runs. |
| `concurrent_explorations` | `u64` | `100` | Max nodes explored in parallel. `0` is treated as `1`. |
| `explorations_per_run` | `u64` | `360` | Max nodes explored per run. |
| `exploration_timeouts_before_prevent_allocations` | `u32` | `3` | Explorations of a BMC in a row that must time out before its `BmcExplorationFailure` alert prevents allocations. Other exploration errors prevent allocations immediately. `1` blocks on the first timeout. Until then the BMC is re-explored ahead of the routine refresh. |
| `create_machines` | `bool` | `true` | When false, SiteExplorer skips creating ManagedHost state machines; the DPU agent (scout) must self-register via DiscoverMachine gRPC endpoint with create_machine=true. BMC preingestion is independent of this setting. Dynamically toggleable. |
| `machines_created_per_run` | `u64` | `100` | Max ManagedHosts created per run. `0` creates none. |
| `machine_creation_concurrency` | `u64` | `4` | ManagedHosts created at the same time within one run, each in its own transaction under its own admin-lock admission permit. Clamped to at most one below `admin_lock_admission_permits`, and still `1` when the permit count is `1`, in which case that single creation holds the only permit while it runs. `1` creates hosts one after another and `0` is treated as `1`. Read at startup. A change needs a restart. |
| `switch_and_power_shelf_pass_interval` | `Duration` | `15m` | Minimum time between extra identify-and-create passes for switches and power shelves whose endpoints have completed preingestion while a run is still creating hosts. A pass starts once the interval has elapsed since host creation started or since the previous pass and the in-flight host creations have finished. The pass also runs at the end of every run, and `switches_created_per_run` and `power_shelves_created_per_run` count across all passes of a run. Without an extra pass, the final pass selects candidates from the completed reports read after probing. Devices absent from that candidate list wait for the next run. Creation still rechecks every allocated alias, so a selected device can be created if its remaining aliases complete before that check. After an extra pass, all remaining passes read fresh reports. The interval is not a maximum readiness delay because the final host batch can outlast it. `0s` disables the extra passes. Read at startup. A change needs a restart. |
| `machine_creation_timeout` | `Duration` | `30m` | Deadline of one ManagedHost creation attempt, counted from the moment the attempt holds its admin-lock admission permit. It covers acquiring a pool connection, the creation transaction, and the after-commit admin address repair together. A transaction still running at the deadline fails the attempt (`outcome="failed"` on `carbide_site_explorer_managed_host_creation_latency_milliseconds`), releases the permit, and closes the database connection instead of returning it to the pool. A later run retries the host. PostgreSQL may still finish the abandoned statement, including a `COMMIT` already sent, so a failed attempt can leave the host created, which the next run then skips, and the abandoned session holds its locks until that statement ends. A repair still running at the deadline leaves the host created and is counted by `carbide_site_explorer_host_admin_address_reconcile_failures_total`. It also closes its connection, and its session holds its locks until its statement ends. The host reconciler runs the same repair for each host with DPUs that it revisits, including a host created in the same run, under the same deadline, counted from the repair's own admission permit. The deadline bounds nothing else. The attempt's work before admission (its reads, DPU loopback and ASN preparation, and the wait for the permit), the reconciler's own transaction, and the other database work of a run are outside it. Keep the value above the PostgreSQL `statement_timeout` (`10min` in the `helm-prereqs` PostgreSQL template), so the server ends a statement before the attempt is abandoned. Must be at least `1s` and at most `24h`, and startup rejects other values. Read at startup. A change needs a restart. |
| `rotate_switch_nvos_credentials` | `bool` | `false` | Deprecated compatibility field; ignored. Every switch enters [NVOS password handling during preingestion](../../../../docs/operations/nvos-password-rotation.md#initial-rotation-during-pre-ingestion). |
| `override_target_ip` | `Option<String>` | — | **Deprecated.** Use `bmc_proxy`. Debug BMC IP override. |
| `override_target_port` | `Option<u16>` | — | **Deprecated.** Use `bmc_proxy`. Debug BMC port override. |
| `bmc_proxy` | `HostPortPair` | — | BMC proxy host:port for integration testing/dev. |
| `allow_changing_bmc_proxy` | `Option<bool>` | *(auto)* | Allow runtime changes to `bmc_proxy`. Auto-detected from initial config. |
| `reset_rate_limit` | `Duration` | `1h` | Minimum time between SiteExplorer-initiated BMC resets. |
| `admin_segment_type_non_dpu` | `bool` | `false` | Non-DPU hosts use `HostInband` admin segment type. |
| `create_power_shelves` | `bool` | `true` | Auto-create Power Shelf state machines for explored shelves with a matching `expected_power_shelves` record. Shelves are discovered at their `expected_power_shelves` static IP even without a DHCP lease. |
| `power_shelves_created_per_run` | `u64` | `1` | Max power shelves created per run. `0` creates none. |
| `create_switches` | `bool` | `true` | Auto-create Switch state machines for explored switches with a matching `expected_switches` record. Disabling creation does not disable switch BMC preingestion or initial NVOS password rotation. |
| `switches_created_per_run` | `u64` | `9` | Max switches created per run. `0` creates none. |
| `host_bluefield_rules` | `HostBlueFieldRules` (array of rule tables) | `[]` | `nico-api` loads these part-number rules at startup and checks them before built-in rules. See [OEM part numbers for host–DPU pairing](../../../../docs/provisioning/boot-interfaces-and-dpu-modes.md#oem-part-numbers-for-hostdpu-pairing). |
| `host_serial_rules` | `HostSerialRules` (array of rule tables) | `[]` | Site-specific Redfish serial sources for host Expected Machine audits, checked in order before built-ins. Chassis patterns in `chassis_assembly` rules select Assembly collection. A later config layer that sets the list replaces it. `nico-api` reads the list at startup. See [Select the host inventory serial number](../../../../docs/provisioning/ingesting-hosts.md#select-the-host-inventory-serial-number). |
| `explore_drive_firmware` | `bool` | `false` | Reads drive firmware versions from each host's Redfish Storage subsystems and reports each enabled drive with a usable model and version as a `Drive_<Model>_<DriveId>` firmware inventory entry. Adds one request per Storage subsystem and per drive to every exploration. |
| `dpu_policy` | `Option<HostDpuPolicy>` | — (effective: `manage`) | Site-wide policy for DPU hardware: `manage`, `nic`, or `ignore`. Per-host `nic` and `ignore` override it; per-host `manage` inherits it for backward compatibility. When omitted, the site default is `manage`. The previous `use_as_nic` value and the legacy `dpu_mode` field with `dpu_mode` / `nic_mode` / `no_dpu` values remain accepted during deserialization. |

### `BmcDriverRule` — `bmc_driver_rules`

Each `[[bmc_driver_rules]]` entry picks drivers for the BMCs whose identity
matches it, so a site can work around hardware that misbehaves before a
release adds a compiled rule. `nico-admin-cli site-explorer drivers <BMC_IP>`
shows the identity a BMC's latest exploration report gives, the driver each
capability uses, and the rule that chose it.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `id` | `String` | **required** | Identifies the rule in selections and errors. Must not be empty or match any other rule, compiled ones included. |
| `matchers` | `Vec<IdentityMatcher>` | `[]` | Conditions that must all hold. A rule without matchers applies to every BMC. |
| `selections` | `Map<Capability, String>` | `{}` | The driver for each capability the rule decides: `unsupported`, `standard`, or the id of a compiled driver for that capability from [`crates/bmc-drivers/src/drivers.rs`](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-drivers/src/drivers.rs). Capabilities are `power`, `bmc_control`, `bios`, `boot_order`, `secure_boot`, `lockdown`, `accounts`, `firmware`, `storage`, `dpu`, `attestation`, `console`, and `super_nic`. `lockdown`, `storage`, `dpu`, `console`, and `super_nic` have no standard driver, so they take `unsupported` or a driver id. |
| `quirks` | `Vec<Quirk>` | `[]` | Firmware quirks from [`crates/bmc-platform/src/quirk.rs`](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-platform/src/quirk.rs), in `snake_case`, added to those of every other matching rule. |

An `IdentityMatcher` is `{ field = ..., pattern = { kind = ..., value = ... } }`.
`field` is one of `service_root_vendor`, `service_root_product`,
`service_root_oem_key`, `manager_id`, `manager_model`, `manager_firmware`,
`system_id`, `system_manufacturer`, `system_model`, `system_sku`,
`system_part_number`, `system_bios_version`, `chassis_id`,
`chassis_manufacturer`, `chassis_model`, `chassis_part_number`, or
`manager_mac_address`, or `{ firmware_inventory = "<entry id>" }` for the
version of one firmware inventory entry. A chassis field matches when any
chassis has a matching value, and `manager_mac_address` matches when any of the
manager's network interfaces has the MAC address. `kind` is one of:

- `exact`, `exact_ascii_case_insensitive`, `prefix`, `contains`, or
  `contains_ascii_case_insensitive`, with a string value.
- `one_of`, with a list of exact values.
- `version_equal`, `version_at_least`, or `version_below`, with a version, or
  `firmware_version_range`, with `{ minimum = ..., maximum = ... }` bounds
  that both count. These apply only to `manager_firmware`,
  `system_bios_version`, and firmware inventory entries.
- `mac_address`, with a MAC address in any case and with `:` or `-`
  separators. It applies only to `manager_mac_address`, which takes no other
  kind.

Capabilities a rule leaves out keep what the compiled rules choose. A rule that
matches `manager_mac_address` names one BMC, so it outranks every other
configured rule. Otherwise, when several configured rules match a BMC and set
the same capability, the one with the most matchers wins. If they tie,
selection fails for that BMC and names the tied rules.

```toml
[[bmc_driver_rules]]
id = "site-gb300-no-power"
matchers = [{ field = "system_model", pattern = { kind = "contains", value = "GB300" } }]
selections = { power = "unsupported" }

# One host whose BMC misbehaves keeps the standard power driver.
[[bmc_driver_rules]]
id = "rack12-node3-standard-power"
matchers = [{ field = "manager_mac_address", pattern = { kind = "mac_address", value = "C4:5A:B1:C8:38:0D" } }]
selections = { power = "standard" }
```

Startup fails on a rule with an empty or repeated `id`, one that selects no
capability and adds no quirk, a driver id this binary does not compile, a
driver for another capability, `standard` for a capability without a standard
driver, an empty or repeated matcher, a version pattern on a field that is not
a version, a `mac_address` pattern on another field or another pattern on
`manager_mac_address`, or a value that is not a MAC address. An unknown key
inside a rule follows the
[unknown-field policy](#nico-api-configuration-reference) like any other key.

### `StateControllerConfig`

Shared by all `*StateControllerConfig` structs (machine, network segment, VPC prefix, extension
service, IB partition, DPA interface, rack, power shelf, switch, SPDM).

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `iteration_time` | `Duration` | `30s` | Target duration for one state controller iteration. |
| `max_object_handling_time` | `Duration` | `3m` | Shared budget for claiming queued objects and evaluating/advancing each object's state, starting before claim connection acquisition and including commit and dispatch. A late claim starts no tasks; a late handler returns `StateHandlerError::Timeout`. Abandoned reservations become eligible again after three times this duration. |
| `max_concurrency` | `usize` | `10` | Max objects advanced in parallel. |
| `processor_dispatch_interval` | `Duration` | `2s` | Max wait time when checking for and dispatching new tasks. |
| `processor_log_interval` | `Duration` | `60s` | How often the processor emits log messages. |
| `metric_emission_interval` | `Duration` | `60s` | How often aggregate metrics are recalculated. |
| `metric_hold_time` | `Duration` | `5m` | How long per-object metrics are held before eviction. |

### `RackStateControllerConfig`

TOML section: `[rack_state_controller]`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |
| `nmx_cluster_switch_mtls_services` | `Vec<SwitchMtlsService>` | N/A (ignored) | **Deprecated.** Accepted and ignored. Rack `ConfigureNmxCluster` binds `nvue_api` before RMS V2. RMS V2 binds NMX-C on the selected primary. gNMI requires an explicit `switch_mtls_services` entry; nmx-telemetry uses the effective service list. |

### `NvLinkDomainStateControllerConfig`

TOML section: `[nvlink_domain_state_controller]`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). Omission uses the shared defaults. |

#### Managed Domain creation

With the top-level `managed_domain` key set to `true`, Core creates a default NVLink Domain for every expected rack group that has no Domain. The Domain covers the whole group.

- **Slot numbering:** In each rack, the lowest Compute `position` becomes slot 1. Compute and Switch members keep their offsets from it. PowerShelf members are ignored. An expected rack group is the declared source of truth, so declare the rack's full layout. Partial declarations can unexpectedly shift slot assignments, and Core does not check them against the hardware.
- **Interval:** Each pass runs every `controller.iteration_time` (default `30s`).
- **Skipped groups:** Core skips a group and retries it on later passes while a Compute or Switch member has no `position`, a rack has a Switch but no Compute, a rack also belongs to another group, or the group has no Compute or Switch member. To fill missing positions from discovered trays, see [Expected Rack Groups](../../../../docs/provisioning/expected-inventory.md).
- **Existing Domains:** Core never changes them.
- **After deletion:** After the group's last Domain finishes deletion, the next pass creates a new default Domain. Set `managed_domain` to `false` before replacing a default Domain with custom ones. Neither deletion nor termination waits for submitted backend jobs, and a replacement Domain can submit jobs to the same racks while they run. Let the running backend jobs finish before any replacement Domain, default or declared, starts on those racks, including after termination leaves a Domain in `Error`.
- **Disabling:** Setting `managed_domain` to `false` stops only default Domain creation. It does not delete any Domain or prevent declaring one.
- **Startup:** Core reads the setting at startup. Changes require a Core restart.

### `SpdmStateControllerConfig`

TOML section: `[spdm_state_controller]`. Changes require an API restart.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |
| `cancellation_timeout` | `Duration` | `2m` | Optional positive duration up to `5m`, such as `30s` or `5m`. Measured from the persisted start of cancellation cleanup across retries and restarts. Operator requests retain their first cleanup start independently of their latest request timestamp. Repeating or switching the target cannot extend cleanup already in progress. While the evidence collection lock is held, the controller attempts BMC task cancellation and polls for completion; without a task ID it waits for this timeout. BMC confirmation or an HTTP 404 or 410 in `WaitForTaskCancellation` releases the lock early. At or after the timeout, the next controller iteration releases the lock without BMC confirmation and finishes as `Waived` for waivers or `Failed` for operator failure and automatic recovery. This grace period spans iterations and is independent of the per-iteration `max_object_handling_time` budget. Zero, negative, malformed, and greater-than-five-minute values fail configuration loading. Omission uses `2m`, including when the section is absent. |

Automatic cleanup requests BMC cancellation when a task is still nonterminal
after a fixed two-minute grace measured from entry into `PollEvidenceCollection`.
This includes `New`, `Starting`, `Running`, and unexpected nonterminal states.
The polling grace is separate from `cancellation_timeout`. If cancellation is
pending, unsupported, or returns an error, the controller enters
`WaitForTaskCancellation`, which only polls. An HTTP 404 or 410 in
`PollEvidenceCollection` also enters `WaitForTaskCancellation`, preserving the
task ID, retry count, and evidence collection claim.

In `WaitForTaskCancellation`, an HTTP 404 or 410 is treated as a stopped task and
releases the claim before the cleanup deadline, without an explicit terminal
task response or cancellation acknowledgement. A stopped task, including one
inferred from HTTP 404 or 410, permits another collection attempt while the
existing collection retry budget remains. The cleanup timeout therefore does
not guarantee that collection attempts cannot overlap. Operator waiver and
failure requests take precedence over automatic retries or failures, but still
wait for a stopped-task result or the cleanup deadline.

The two-minute polling check requires a successful task response. Client creation
errors, task lookup errors other than HTTP 404 or 410, and evidence fetch errors
retry the existing state without entering automatic cleanup. An operator waiver
or failure request starts bounded cleanup for such a stuck job.

### `SwitchStateControllerConfig`

TOML section: `[switch_state_controller]`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |
| `switch_mtls_services` | `Vec<SwitchMtlsService>` | All four services before role filtering | Services selected for switch mTLS certificate operations. |

Omit the field or specify an empty list to use the default. A non-empty list
replaces the default. Pre-ingestion omits primary-only cluster applications.
The switch state controller omits those applications on non-primary switches.
The direct `ComponentConfigureSwitchCertificate` RPC forwards the effective
list. Rack `ConfigureNmxCluster` uses that list for primary nmx-telemetry and
requires an explicit entry for gNMI.

`switch_mtls_services` accepts these RMS service values:

| Value | RMS service description |
|-------|-------------------------|
| `nvue_api` | NVUE REST API service |
| `scale_up_fabric_telemetry` | Scale-up fabric telemetry service |
| `scale_up_fabric_manager` | Scale-up fabric manager service |
| `scale_up_fabric_telemetry_interface` | Scale-up fabric telemetry interface service |

Switch pre-ingestion excludes `scale_up_fabric_manager` and
`scale_up_fabric_telemetry`. If no services remain, either submission phase
returns an error and retains its state. After repairing this site setting,
restart `nico-api` to load the new service list and retry the retained phase;
polling a saved job does not repeat this check. Otherwise it clears
stale mTLS bindings and installs certificates after initial NVOS password
rotation and before firmware checks.

Rack `ConfigureNmxCluster` always applies `nvue_api` to every switch and also
applies `scale_up_fabric_telemetry_interface` when explicitly configured. RMS V2 selects
the primary, binds NMX-C to the current NVUE material, and reconciles the fabric.
NICo then binds `scale_up_fabric_telemetry` on that primary when selected by the effective service list.
Binding a cluster application can enable cluster state on its target switch.
For workflow scope, see
[Switch Certificate Configuration](https://docs.nvidia.com/infra-controller/documentation/architecture/state-machines/switch-certificate-configuration).

### `ObservabilityConfig`

TOML section: `[observability]`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `per_object_metrics_for_classifications` | `Vec<HealthAlertClassification>` | `[]` | Health alert classifications for which the per-object metric `carbide_object_unhealthy_by_classification_count` is emitted, labeled with `object_type` (e.g. `machine`, `switch`, `rack`, `power_shelf`) and `object_id`. Each entry adds up to one extra time series per matching object, so it defaults to empty (disabled) to keep metric cardinality bounded. When empty, the metric is not registered or exposed at all; aggregate health metrics are unaffected regardless. |
| `per_object_state_metrics` | `PerObjectStateMetricsConfig` | disabled | High-cardinality per-object state, SLA, manual-intervention, trait, and association metrics served from a dedicated listener. |

### `PerObjectStateMetricsConfig`

TOML section: `[observability.per_object_state_metrics]`.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Registers per-object state metrics and starts the dedicated listener. When `object_types` is empty, registration and the listener are both skipped even if this is `true`. |
| `listen_address` | `SocketAddr` | `[::]:9091` | Dual-stack address serving `/metrics`; the Helm chart derives it from `service.perObjectStateMetrics.port`. |
| `object_types` | `Vec<PerObjectStateMetricObjectType>` | all supported types | Types to publish: `machine`, `switch`, `power_shelf`, `rack`, `network_segment`, `vpc_prefix`, `spdm_attestation`, `ib_partition`, `nvlink_domain`, and/or `extension_service`. An empty list publishes no state series and skips the dedicated listener. |

### `MachineStateControllerConfig`

TOML section: `[machine_state_controller]`.

For `spdm_attester_selection_timeout`, environment values override the site
override, which overrides the base configuration file. Changes require an API
restart.

Extends `StateControllerConfig` with:

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `spdm_attester_selection_timeout` | `Duration` | `30s` | Optional positive duration up to `3m`, such as `500ms`, `30s` or `3m`. One total budget per managed-host SPDM selection during triggering, terminal-job polling and failed-state recovery, including database/profile lookup, client creation and both Redfish reads. It does not reset between phases. Expiry returns an error, preserves the lifecycle state and job, and permits a later iteration to retry. The enclosing `controller.max_object_handling_time` can expire earlier. Zero, negative, malformed and greater-than-three-minute values fail configuration loading. Omission uses `30s`, including when this section is absent. Read at startup; changes require an API restart. API-triggered attestation and assessment retain their request-supplied timeouts. |
| `dpu_wait_time` | `Duration` | `5m` | Time before a DPU is considered definitively down. |
| `power_down_wait` | `Duration` | `2m` | Wait after power-down before powering on. |
| `failure_retry_time` | `Duration` | `90m` | Time before re-triggering reboot if machine hasn't called back. |
| `instance_reboot_queue_enabled` | `bool` | `false` | Queues new ordinary instance reboots for the machine controller. When `false`, the API uses its existing synchronous BMC call; saved queued requests still reconcile. Active NIC firmware work and retained queued reboots reject competing `InvokeInstancePower` calls in either mode; other unfinished mlx* commands block them only when queueing is enabled. When `true`, API success acknowledges the saved request, and the controller sends it later. Read at startup; changes require an API restart. Keep disabled until [unresolved-command recovery](https://github.com/dsx-ai-factory/infra-controller/issues/8942) is available, [power coordination](https://github.com/dsx-ai-factory/infra-controller/issues/8940) is implemented and qualified, and all Core readers support the stored reboot owner. Before rollback, remove this key from effective configuration and restart every writer on compatible Core to stop new requests. Then reconcile pending requests and remove or replace all retained reboot owners, including settled records, before starting older readers. Older strict config readers reject the key even when it is `false`. This guards the reboot API rollout; it does not enable NIC firmware updates. [NIC rollout](https://github.com/dsx-ai-factory/infra-controller/issues/8946) also requires this writer protection. |
| `dpu_up_threshold` | `Duration` | `5m` | Max time without DPU health report before assuming it's down. |
| `scout_reporting_timeout` | `Duration` | `5m` | Time without a Scout heartbeat before the controller reports the host unhealthy. Each new idle NIC update reservation also requires a physical Scout poll sampled less than this duration ago. Zero prevents new idle reservations. |
| `waiting_for_measurements_timeout` | `Duration` | `4h` | How long a host may remain in WaitingForMeasurements before being escalated to Failed. |
| `uefi_boot_wait` | `Duration` | `5m` | Wait time for UEFI boot completion after host reboot. |
| `max_bios_config_retries` | `u32` | `3` | Shared retry budget for automated host boot-configuration convergence across BIOS recovery and boot-order verification. |
| `full_lockdown_recovery_enabled` | `bool` | `false` | Allows new full-lockdown recovery entries for explored BMC vendor `LenovoAMI` with model `HG635N_V2`, and vendor `Lenovo` with model `ThinkSystem SR680a V3`. Supported recovery already in progress continues when disabled. Enable only after all machine-state readers support the recovery state; see [full-lockdown recovery rollout](../../../../docs/operations/firmware-updates/host-firmware.md#full-lockdown-recovery-rollout) for rollout and rollback requirements. |
| `polling_bios_setup_stuck_threshold` | `Duration` | `15m` | Time in PollingBiosSetup with `is_bios_setup == false` before recovery escalation. |
| `boot_interface_observation_interval` | `Duration` | `10m` | Positive time between successful Redfish observations of an already-verified boot interface. |
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |

The Redfish observation is read-only. A successful match refreshes the last
observation timestamp. A mismatch records a new pending generation for the same
desired target: Ready enters the existing boot-configuration flow on its next
controller sweep, while Assigned defers remediation until release. Failed reads
and skipped observations preserve the last successful observation and retry on
a later controller iteration.

The controller skips periodic observation for locked Supermicro hosts because
their reported boot-order view remains stale until lockdown is disabled and the
host is rebooted. Profiles configured with `disable_lockdown = true` use the
normal observation path.

### `NetworkSegmentStateControllerConfig`

Extends `StateControllerConfig` with:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `network_segment_drain_time` | `Duration` | `5m` | Time a network segment must have 0 allocated IPs before release. |
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |

### `VpcPrefixStateControllerConfig`

Extends `StateControllerConfig` with:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `vpc_prefix_drain_time` | `Duration` | `5m` | Time a VPC prefix must have 0 referencing network prefixes before release. |
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |

### `ExtensionServiceStateControllerConfig`

TOML section: `[extension_service_state_controller]`.

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `controller` | `StateControllerConfig` | *(default)* | Common state controller timing (see [StateControllerConfig](#statecontrollerconfig)). |

### `FirmwareGlobal`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `autoupdate` | `bool` | `false` | Enable automatic host firmware updates. |
| `host_enable_autoupdate` | `Vec<String>` | `[]` | Legacy field; automatic host selection does not read it. |
| `host_disable_autoupdate` | `Vec<String>` | `[]` | Host machine IDs excluded from automatic host selection. |
| `run_interval` | `Duration` | `30s` | Firmware manager polling interval. |
| `max_uploads` | `usize` | `4` | Max concurrent firmware uploads. |
| `concurrency_limit` | `usize` | `16` | Maximum number of pre-ingestion endpoint tasks running concurrently within one pass. Separate from Machine Update Manager capacity for managed hosts. Use a positive value no greater than Tokio's semaphore maximum (`usize::MAX >> 3`). `0` stalls a nonempty pass; values above that maximum panic when the pass starts. |
| `firmware_directory` | `PathBuf` | `/opt/nico/firmware` | Firmware binary storage directory. |
| `firmware_download_cache_directory` | `PathBuf` | `/mnt/persistence/fw/download-cache` | Writable directory used to cache downloaded firmware artifacts. |
| `downloads` | `FirmwareDownloadConfig` | *(see below)* | Shared downloader limits, applied at Core startup. |
| `nic_firmware_cache_capacity_bytes` | `u64` | `17179869184` (16 GiB) | Maximum payload bytes in `<firmware_download_cache_directory>/digest-v1`, including partial files and active download reservations. Accepts `1` through `1099511627776` (1 TiB), at least `downloads.max_download_bytes`. Active operations and readers prevent eviction. Verified files already present remain readable after a capacity reduction; new reservations require free space. Legacy URL-cache files are outside this limit. Each Core process must use its own cache directory; sharing it between processes is unsupported. Changes require a Core restart. |
| `nic_firmware_delivery_mode` | `FirmwareDeliveryMode` | `site_cache` | Site policy for new NIC firmware operations. Accepts `site_cache` for authenticated Core delivery or `direct` for anonymous origin HTTP(S). Changes require a Core restart; each admitted operation freezes its mode. |
| `nic_firmware_updates_enabled` | `bool` | `false` | Check selected NIC firmware during ingestion, ordinary instance release, and automatic maintenance of idle Ready hosts. Changes require a Core restart. Already-admitted operations continue when disabled; release retains unresolved writes and waits if a new flash is needed while updates are disabled or no profile is selected. |
| `nic_firmware_platforms` | `Vec<NicFirmwarePlatform>` | `[]` | Qualified host DMI and NIC part-number/PSID combinations with tested execution options, described below. An omitted or empty list qualifies no hardware. |
| `host_firmware_upgrade_retry_interval` | `Duration` | `60m` | Retry delay for failed host firmware upgrades. |
| `instance_updates_manual_tagging` | `bool` | `true` if field omitted; `false` if merged table absent | When `true`, automatic host candidate discovery requires top-level `Ready`. When `false`, discovery skips this state filter; `Ready` candidates still sort first. Other admission and [execution gates](../../../../docs/operations/firmware-updates/host-firmware.md#scheduling-gates) still apply. |
| `no_reset_retries` | `bool` | `false` | Disable retry logic after BMC resets. |
| `hgx_bmc_gpu_reboot_delay` | `Duration` | `30s` | Delay after GPU reboot before HGX BMC access. |
| `requires_manual_upgrade` | `bool` | `false` | Force all firmware upgrades to require admin approval. |
| `max_concurrent_bfb_copies` | `usize` | `10` | Maximum number of concurrent BFB copy operations. |

Set `instance_updates_manual_tagging` explicitly. Core merges base configuration,
site configuration, and `CARBIDE_API_` overrides before applying defaults.
If the merged `firmware_global` table omits this field, its value is `true`;
if that table is absent, its value is `false`. A `[firmware_global.downloads]`
section also creates the parent table. The chart's bundled base configuration
includes this table, so its omitted-field default is `true`.

Core loads these settings at startup using base configuration, site configuration, then `CARBIDE_API_` environment overrides. Admission freezes `firmware_global.nic_firmware_delivery_mode` in each operation. Changing that setting alone does not start an update. Saved operations retain their mode; an omitted mode in an older operation means `Direct`, independently of the site's `site_cache` default. Legacy host-script and DPU firmware updates do not use this setting. Refer to [supervised firmware operations](../../../libmlx/README.md#supervised-firmware-operations) for delivery behavior.

`firmware_global.nic_firmware_updates_enabled` and `firmware_global.nic_firmware_platforms` require the [lifecycle implementation](https://github.com/dsx-ai-factory/infra-controller/issues/6680); automatic Ready maintenance additionally requires the [idle update implementation](https://github.com/dsx-ai-factory/infra-controller/issues/6681). Admission defaults to disabled, and no platform entries ship. Apply the same admission policy to all Core replicas. At sites already using NIC updates, disable this setting and restart every Core replica before upgrading the first reader. Upgrade all Core readers before enabling it for qualified hardware. An empty platform list prevents flashing, but Core can still save a pending request that an older reader rejects. Disabling does not remove those records, so it does not make rollback to an older reader supported. Hardware and deployment qualification remains tracked in [#8946](https://github.com/dsx-ai-factory/infra-controller/issues/8946); operator guidance is maintained separately in [#8856](https://github.com/dsx-ai-factory/infra-controller/issues/8856).

For the default `site_cache` delivery mode, deploy a Scout build that advertises `nic_firmware_site_cache_supported` and its matching `mlx-firmware-supervisor` on eligible hosts before enabling idle updates. Until the physical Scout advertises support, Ready polls return no idle preparation action and the host waits for a reservation. A physical poll refreshes the contact sample when its reported support changes or the sample reaches half the reporting timeout. Once the sample reaches a full timeout, a returning Scout must collect fresh inventory before reservation. Refer to [supervised NIC firmware updates](../../../scout/README.md#supervised-nic-firmware-updates) for the supervisor requirements.

Disabling idle updates retains pending Ready requests. A live admin query still returns diagnostics, but Core preserves the request’s Scout inventory. If profile assignment needs to select a newly discovered card, a populated whole-host report from Scout can refresh that stored inventory while updates are disabled.

At sites with both DPA and S-VPC enabled, deploy a Scout that supports `idle_mlx_device_info_report` for on-demand Ready inventory in either delivery mode. This action collects firmware evidence without registering SuperNIC interfaces for SPX allocation. Older Scouts skip this request. A separate complete inventory collected and received after the applicable cutoff can still supply the evidence.

Release enrolls NIC checking on entry to `Deprovision` cleanup, including entry from failure recovery, when updates are enabled or unresolved writes remain. The check runs after cleanup, validation, and already-started host or DPU reprovisioning, before the host becomes available for allocation. Any new flash uses the current selection; a missing selection does not restore a historical image.

Each `nic_firmware_platforms` entry requires `sys_vendor`, `product_name`, `part_number`, `psid`, and `options`. Identities are literal, case-sensitive strings of 1–256 UTF-8 bytes, without surrounding whitespace or control characters. Duplicate four-field identities are rejected. The DMI pair comes from stored host discovery; the PN/PSID pair comes from fresh whole-host NIC inventory. Every changed card must match an entry, and all changed cards on a host must use identical options. Retain entries needed by recorded restoration obligations until those obligations clear.

In TOML, entries use `[[firmware_global.nic_firmware_platforms]]` with an `[firmware_global.nic_firmware_platforms.options]` table. The `verify_image`, `verify_version`, and `activation` options are required. Encode host reboot as `activation = "HostReboot"` in the `options` table. Encode card reset with a `[firmware_global.nic_firmware_platforms.options.activation.CardReset]` table containing required `reset_level` (`0`–`255`). Card reset also accepts optional `post_reset_verify_retry_interval_seconds` and `post_reset_verify_timeout_seconds`, each `1`–`1800` seconds. Omission uses the supervisor defaults of 10 and 1800 seconds. These timings apply only to card reset with at least one verification enabled; explicit values are validated even when verification is disabled.

Admin power control rejects requests when the resolved owning host is observed in `NicFirmwareUpdating` or with an unfinished instance reboot. Manual BFB recovery rejects already-ingested DPUs. These checks apply independently of `nic_firmware_updates_enabled`; the setting does not impose a site-wide block on either operation.

The catalog selects profiles, versions, artifacts, and digests; the platform list does not select them. Accepted configuration syntax does not establish that a reset level or platform is safe. Keep admission disabled until the deployment qualification and operator recovery prerequisites tracked in [#8946](https://github.com/dsx-ai-factory/infra-controller/issues/8946) are satisfied.

### `FirmwareDownloadConfig`

Optional TOML section: `[firmware_global.downloads]`. Omitted fields use the
defaults below. Core rejects out-of-range values at startup; changes require a
restart. Base configuration is overridden by site configuration, then
`CARBIDE_API_` environment configuration.

See the [firmware download operational guide](../../../../docs/operations/firmware-updates/configuration.md#firmware-downloads)
for affected workflows, deployment guidance, and failure handling. For NIC site-cache requests, see
[request admission, reader limits and retry responses](../../../../docs/operations/firmware-updates/configuration.md#scout-nic-firmware-delivery).
The request and reader limits are independent of `max_concurrent_downloads`.

| Field | Type | Default | Accepted range and behavior |
| ------- | ------ | --------- | ------------- |
| `max_concurrent_downloads` | `usize` | `4` | `1`–`16` workers per Core process, shared by NIC artifact checks, legacy firmware updates and pre-ingestion. A busy pool queues no download waiter. The caller polls again, even for cached content. A worker stays occupied through filesystem work and cleanup after cancellation. |
| `max_download_bytes` | `u64` | `4294967296` (4 GiB) | `1`–`17179869184` (16 GiB) bytes per HTTP response body, counted while streaming regardless of `Content-Length`. Each active NIC transfer reserves this many cache bytes, so `nic_firmware_cache_capacity_bytes` must cover at least one maximum transfer. |
| `connect_timeout_seconds` | `u64` | `30` | `1`–`300` seconds to connect. |
| `read_timeout_seconds` | `u64` | `60` | `1`–`600` seconds from starting the request through receiving final response headers, including connection establishment; then an idle timer that resets after each body read. |
| `request_timeout_seconds` | `u64` | `1800` | `1`–`7200` seconds for one HTTP request, from connecting through body completion. |

Connection and read timeouts must not exceed the whole-request timeout. Before
headers, the first expired timer wins, so a shorter read timeout also caps
connection establishment. These are HTTP transport deadlines, not hard deadlines
for local filesystem operations, cache verification, hashing, or cleanup. A
blocked filesystem operation retains its worker slot; timeout detection can wait
for that operation to finish. The whole-request clock continues while received
bytes are written to disk, but cannot interrupt the physical write.

The defaults are initial resource-policy guardrails, not measured site capacity:
four workers allow concurrent host work while limiting parallel transfers, and
4 GiB per response gives a nominal 16 GiB HTTP staging envelope. At both hard
maxima the envelope is 256 GiB per Core process. Retained cache and local copies
are outside this size envelope. Check artifact sizes, available storage, and
source transfer rates before selecting larger values. The 30-second connection,
60-second initial/read-idle, and 30-minute request defaults distinguish stalled
sources from a progressing large transfer; they do not resume partial downloads.

Local-file copies share worker capacity without HTTP size or timeout limits.
Optional legacy checksums remain optional. A timed-out or oversized HTTP transfer
fails without publishing its partial file; the polling retry contract still
applies. BFB delivery, retained cache storage, and firmware upload/flash
concurrency have separate owners and limits.

### `MachineUpdater`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `instance_autoreboot_period` | `Option<TimePeriod>` | — | UTC time window for automatic machine reboots. |
| `max_concurrent_machine_updates_absolute` | `Option<i32>` | — | Absolute input to the [shared ceiling for new automatic requests](../../../../docs/operations/firmware-updates.md#shared-host-capacity), including legacy configuration precedence. |
| `max_concurrent_machine_updates_percent` | `Option<i32>` | — | Percentage input to the [shared ceiling for new automatic requests](../../../../docs/operations/firmware-updates.md#shared-host-capacity); refer to that policy for health subtraction and precedence. |

### `PowerManagerOptions`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enable power management. |
| `next_try_duration_on_success` | `Duration` | `5m` | Retry interval after successful power operation. |
| `next_try_duration_on_failure` | `Duration` | `2m` | Retry interval after failed power operation. |
| `wait_duration_until_host_reboot` | `Duration` | `15m` | Wait after power-down before powering on host. |

### `VmaasConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `allow_instance_vf` | `bool` | `true` | Global instance-VF admission switch for creation and network updates. `false` rejects every VF. For a DPF-managed host with intercept topology, `true` additionally requires every requested VF ID to be explicitly selected by that topology. Topology-free BF3 and generic BF4 preserve historical boolean-only admission, while topology-free Astra admits only its provisioned VF0 through VF13 inventory. Admission for a non-DPF host additionally requires the VF to be present in the effective `hbn_reps` and `dpu_config.num_of_vfs` inventory. |
| `hbn_reps` | `Option<String>` | — | Comma-separated representors HBN is expected to use during DPU provisioning. For non-DPF instance admission, `pf0vfN` entries and inclusive `pf0vfN-pf0vfM` ranges select tenant VFs, capped by `dpu_config.num_of_vfs`; other representors do not select tenant VFs. Omitted or empty values use HBN's VF0 through VF13 fallback. Malformed PF0 VF selectors cause instance creation and network updates to fail validation. DPF-managed hosts ignore this field for admission. |
| `bridging` | `Option<HostRepresentorBridgingConfig>` | — | Provisioning-time topology for bridges inserted between host representors and HBN or DPF's `br-sfc`. Under DPF, a present `vmaas_config` makes this map the complete configurable PF/VF inventory and requires exactly one PF entry. |

### `HostRepresentorBridgingConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `hbn_bridge` | `String` | `"br-hbn"` | HBN/SFC bridge that host-representor patch ports attach to during BlueField provisioning. |
| `host_representor_intercept_bridging` | `HashMap<String, HostInterceptBridging>` | `{}` | Host-owned PF/VF representor bridge layout keyed by the legacy representor name. Non-skipped entries are sent to pre-DPF BlueField provisioning as `<representor>:<bridge>:<patch_port>`. When DPF is enabled, this map replaces the static PF/VF inventory; an absent map, empty map, or VF-only map is rejected because FMDS requires the selected PF. |

### `HostInterceptBridging`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `bridge` | `String` | **required** | Bridge that sits between the host PF/VF representor and br-hbn or br-sfc. |
| `patch_port` | `String` | **required** | Patch port on this bridge that connects it toward HBN or SFC. |
| `skip_create` | `bool` | `false` | When true, the entry is omitted from provisioning-time bridge creation. |
| `dpf_interface` | `Option<DpfInterfaceIdentity>` | — | Typed DPF PF/VF selection. Optional and ignored by pre-DPF provisioning, but required for every map entry when DPF is enabled. The surrounding legacy map key is never parsed as DPF identity. |

When DPF is enabled, `skip_create=true` is rejected. `bridge` is a Linux netdev name and must contain 1–15 lowercase ASCII letters, digits, or hyphens and start with a letter. `patch_port` is an OVS patch-interface name rather than a Linux netdev: it must be non-empty, start with a lowercase ASCII letter, and contain only lowercase ASCII letters, digits, hyphens, or underscores. NICo does not apply the Linux 15-character limit to patch ports. Both names must be unique across the configured topology and its generated local patch ports. DPF requires exactly one configured PF and also rejects duplicate identities, generated-name collisions, BF3 raw-representor collisions, configurations spanning more than one selected controller/PF parent, hardware VF counts above 126, and VFs whose `vf_id` is greater than 15 or greater than or equal to `dpu_config.num_of_vfs`. PF selection is independent of that VF count. For Astra, NICo additionally reserves `br-xplane`, the fixed `brcx-r{0..3}swpln{0..1}` rail bridges, Weave's `br-dhcp-r{0..3}swpln{0..1}` and `br-drop-r{0..3}swpln{0..1}` bridges, and both orientations of DPF-generated patch ports for the sanitized `brcx{rail}` and `brxplane` bridges, each ending in exactly eight lowercase hexadecimal digits.

Pre-DPF bridging configurations retain their existing provisioning behavior:
`dpf_interface` may be omitted, `skip_create=true` remains valid, `hbn_bridge` still defaults to
`br-hbn`, and the sorted provisioning value remains exactly
`<representor>:<bridge>:<patch_port>`. DPF ignores `hbn_reps`, derives
`br-sfc` internally, and uses the typed identity rather than the map key.

For a DPF-managed host with a configured intercept inventory, the topology is exclusively the complete configured PF/VF inventory. NICo retains the fixed `p0` and `p1` physical interfaces and assigns both to HBN. Every configured PF or VF becomes a Patch interface between `br-sfc` and its configured intermediate bridge and is assigned to HBN and DHCP; only the selected PF is also assigned to FMDS. The selected hardware PF is exposed inside HBN as `pf0hpf_if`, and VF identity `vf_id` as `pf0vf{vf_id}_if`, regardless of the configured controller and PF identifiers. DHCP exposes them as `d_pf0hpf_if` and `d_pf0vf{vf_id}_if`; FMDS exposes the selected PF as `f_pf0hpf_if`. For `P` configured PFs and `V` configured VFs, NICo manages `2 + P + V` HBN endpoints, `P + V` DHCP endpoints, and `P` FMDS endpoints, for `2 + 3P + 2V` total SF-backed service endpoints. The one-selected-PF contract requires `P = 1`; together with the VF15 bound, it permits at most 19 generated HBN interfaces. The generated HBN inventory may not exceed 32 interfaces. With `allow_instance_vf=true`, instance creation and network updates admit only the explicitly configured VF IDs; a PF-only topology therefore admits no instance VFs.

BF4 Astra follows the same topology-backed PF/VF inventory and instance-admission contract while retaining its NICo-owned CX and xplane Patch interfaces. Its `DPUFlavorTemplate` resolves configured PF identities using BF4 `phys_port_name` discovery, creates the configured intermediate bridges, and emits DHCP ACLs for the selected endpoints. With the required one PF and `V` VFs, that inventory has `5 + 2V` service endpoints. Astra adds eight SFs for the DOCA Weave DHCP Agent and four SFs of capacity headroom, so its base SF commitment is `17 + 2V`. Service-VPC slots, endpoint reservations, and independent headroom add `2*S + A_max + X`, plus any additional direct SF demand, as described under [DpuConfig](#dpuconfig). It ignores `dpf.pf_total_sf_reserved`. Without intercept topology, Astra retains its established static VF0 through VF13 inventory.

### Migrating Existing DPF Deployments to Intercept Topology

Intercept topology is site-wide. NICo supplies the same configured PF/VF inventory to every enabled deployment profile. When the namespace is already deployment-scoped, the first topology-backed startup automatically removes only the historical scoped PF/VF ServiceInterfaces for the fixed-xplane profile. Other scoped profiles require manual cleanup. A separate change from unscoped to scoped mode removes every unscoped ServiceInterface automatically, so follow the procedure below with all replicas stopped rather than overlapping the two migrations. This transition is not safe as an ordinary rolling upgrade because DPF resources are applied during startup: an old-version replica that initializes while cleanup is in progress can reapply topology-free interfaces after the new replica deletes them.

1. Configure the incoming release with `dpf.dpu_service_sync_enabled=false`, prevent new allocations on every affected DPF host, and drain affected tenant workloads.
2. Stop every old NICo API replica.
3. Delete the topology-free PF/VF ServiceInterfaces for each affected BF3, BF3 GB200, and generic BF4 profile, and wait for DPF to finish deletion. In scoped mode, delete `pf0hpf-{suffix}`, `pf0vf{vf}-{suffix}`, and `pf1hpf-{suffix}` when present, where `{suffix}` is `bf3`, `bf3gb200`, or `bf4`. In unscoped mode, omit the suffix. Do not delete `p0` or `p1`.
4. Start one new replica with the intercept topology configured. When BF4 Astra is configured, startup deletes only `pf0hpf-astra`, `pf1hpf-astra`, and `pf0vf0-astra` through `pf0vf13-astra`, waits for DPF to finish deletion, and then applies the topology-backed PF/VF ServiceInterfaces. It retains scoped `p0` and `p1`, fixed Astra CX/xplane Patch interfaces, and immutable historical `DPUFlavorTemplate` resources.
5. If deletion remains incomplete for ten minutes, inspect DPUServiceInterface deletion and finalizer status. NICo logs an operator error and continues waiting in the same startup attempt. It does not apply replacement interfaces early.
6. Re-ingest every affected DPU and verify its flavor or flavor template, ServiceInterfaces, mandatory services, and Ready state.
7. Scale the new release, restore `dpf.dpu_service_sync_enabled=true`, restart NICo to load that setting, and resume allocations.

### Reversing or Changing Intercept Topology

Reverse and subsequent topology changes are site-wide, manual operations that require the same safety envelope as initial enablement.

1. Configure the incoming release with `dpf.dpu_service_sync_enabled=false`, prevent new allocations on every affected DPF host, and drain tenant workloads.
2. Stop every NICo API replica.
3. Delete the current topology-specific ServiceInterfaces for every affected profile and wait for DPF to finish deletion. In scoped mode, delete `c{controller}pf{pf}-{suffix}` and `c{controller}pf{pf}vf{vf}-{suffix}`, where `{suffix}` is `bf3`, `bf3gb200`, `bf4`, or `astra`. In unscoped mode, omit the suffix. Do not delete `p0`, `p1`, or fixed Astra CX/xplane Patch interfaces.
4. To return to topology-free mode, remove the entire effective parent configuration block that contains `allow_instance_vf`, `hbn_reps`, and `bridging` from every merged configuration file and environment-variable override. Removing only `bridging` or its interface map leaves a configured empty topology and causes startup validation to fail. To change the topology, configure the complete replacement instead.
5. Start one new replica.
6. Re-ingest each affected DPU and verify its flavor or flavor template, ServiceInterfaces, mandatory services, and Ready state.
7. Scale the new release, restore `dpf.dpu_service_sync_enabled=true`, restart NICo to load that setting, and resume allocations.

For a DPF-managed host with no configured intercept topology, BF3 and generic BF4 derive their inventory from the established static VF0–VF13 layout but omit every VF whose ID is greater than or equal to `dpu_config.num_of_vfs`. At the default value of 16, the full VF0–VF13 inventory and its VF0–VF7 DHCP subset remain. Setting `dpf.dhcp_on_all_static_vfs = true` instead chains DHCP on every retained static VF and also claims VF14 and VF15 with HBN and DHCP endpoints; it is an opt-in inventory transition that needs a large enough `pf_total_sf_reserved` and DPU re-ingestion. These profiles retain historical boolean-only instance admission in this mode. Their `pf_total_sf_reserved` value is the complete `PF_TOTAL_SF` pool and defaults to `30`. Their managed endpoints and all service-VPC and additional SF reservations must fit inside it, subject to the [deployment capacity limits](#dpuconfig). BF3 GB200 performs the same capacity validation but always emits `PF_TOTAL_SF=128`. Topology-free Astra does not use `dpu_config.num_of_vfs` to filter its inventory and retains the complete VF0–VF13 static inventory for provisioning and admission. Its base SF commitment is 40 from 28 service endpoints, eight Weave DHCP Agent SFs, and four headroom SFs, before adding `2*S + A_max + X` for service slots, endpoint reservations, and independent headroom, plus any additional direct SF demand. Reconciling these DPF inventory and DHCP surfaces would change existing ServiceInterfaces and the hashed DPUFlavor or DPUFlavorTemplate, so other inventory transitions require controlled cleanup and DPU re-ingestion.

For a non-DPF host, instance admission follows HBN's representor selection even when DPF is enabled for the site. Explicit `hbn_reps` entries select PF0 VFs by individual ID or inclusive range, and `dpu_config.num_of_vfs` caps that selection to the configured hardware population. Omitted or empty `hbn_reps` values use HBN's VF0–VF13 fallback.

### `DpfInterfaceIdentity`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `controller_id` | `u8` | **required** | DPF controller number (`0..=255`) containing the selected PF or VF. |
| `pf_id` | `u8` | **required** | PF identifier (`0..=255`) on the selected controller. |
| `vf_id` | `Option<u8>` | — | VF identifier. Omission selects the PF. Under DPF intercept topology, presence selects that VF and requires both `vf_id <= 15` and `vf_id < dpu_config.num_of_vfs`; pre-DPF provisioning ignores this typed field. |

### `DpuConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `bootstrap_ca_source` | `BootstrapCaSource` | `legacy_download` | How non-DPF DPUs obtain the API trust anchor: `legacy_download`, `embedded`, or `mounted`. Omitting the field preserves the historical PXE download. The field is not sent to host Scout boots. Non-network modes do not fall back to downloading. |
| `dpu_nic_firmware_initial_update_enabled` | `bool` | `false` | Enable DPU NIC firmware updates on initial discovery. |
| `dpu_nic_firmware_reprovision_update_enabled` | `bool` | `true` | Enable DPU NIC firmware updates on reprovisioning. |
| `dpu_models` | `HashMap<String, Firmware>` | *(BF2+BF3 defaults)* | DPU model firmware definitions. |
| `dpu_nic_firmware_update_versions` | `Vec<String>` | *(BF2+BF3 NIC versions)* | DPU NIC firmware version strings. |
| `dpu_enable_secure_boot` | `bool` | `false` | Enable secure boot flow for DPU provisioning via Redfish. |
| `num_of_vfs` | `u32` | `16` | Number of hardware VFs configured per DPU PF for BF3 and generic BF4 during BlueField provisioning. Max `126`. Under DPF, changing this value changes the immutable BF3/generic-BF4 flavor and requires a carbide-api restart and DPU reprovisioning. In topology-free BF3/generic-BF4 deployments, static VF ServiceInterfaces whose IDs are greater than or equal to this value are omitted. Reducing it below the previous effective VF count therefore requires operators to stop NICo, remove the omitted NICo ServiceInterfaces, re-ingest the DPUs, and restart because NICo does not prune them. Astra always emits `NUM_OF_VFS=46`, and this value does not shrink its topology-free VF0–VF13 inventory or change its flavor. Configured intercept inventories for every DPF profile remain valid only while every selected `vf_id` is both lower than this value and no greater than 15. |
| `service_vpc_slot_count` | `u32` | `0` | Number of fixed local VPC slots per DPU on BF3, BF3 GB200, generic BF4, and BF4 Astra. Each slot adds one HBN SF, one DHCP SF, an isolated `br-svc-<index>` bridge, and the fixed HBN patch/chain. HBN netdevs are `iface_svc_<index>`. DHCP netdevs are `d_iface_svc_<index>`. The total HBN interface demand must not exceed 32. Generated SFs must also fit the configured pool and supported platform envelope. A positive count requires `tenant_prefix_overlap_enabled = false` and an unset `site_global_vpc_vni`, even when DPF is disabled. |
| `max_active_service_vpc_interfaces_per_dpu` | `u32` | `0` | Reserved maximum active or terminating service-facing interfaces per DPU. Each endpoint reserves one SF, including separate services sharing a VPC slot. A positive value requires positive `service_vpc_slot_count`. Positive slots with zero endpoint capacity can be provisioned before admission is enabled. Independent of `additional_managed_sf`. |
| `allow_service_vpc_tenant_overlap` | `bool` | `false` | Allows service-facing and tenant-host interfaces on the same instance to use the same VPC. Omission and explicit `false` are equivalent; non-boolean TOML values fail configuration parsing. When false, create and update reject a newly introduced overlap with `FAILED_PRECONDITION` and commit no part of the request. Existing exact host and service bindings that already overlap remain valid during unrelated retries, removal, and updates, but changing either binding is a new overlap and is rejected. Terminating service attachments retain their bindings until cleanup, so they continue to participate in this check. This process-start setting has no dynamic reload or per-request override; every Core replica must use the same value. Changing it does not alter DPU inventory and does not require DPU reprovisioning. Set it to true only when the deployment deliberately permits tenant OS connectivity to service VPCs. |
| `additional_managed_sf` | `u32` | `0` | Independent generic SF headroom without generated interfaces. Added once alongside the fixed slot inventory and service-endpoint reservation when sizing or validating `PF_TOTAL_SF`. Astra adds it to its inventory-derived commitment and checks the resulting pool against its deployment's `max_sf_per_pf`. |
| `restart_ovs_on_use_admin_network_change` | `bool` | `false` | Restart OVS on DPU-OS agents when host `use_admin_network` changes. Containerized agents skip the local service restart and still ACK the network config. |

Both service counts accept nonnegative TOML integers representable as `u32`. Negative, noninteger and overflowing values fail parsing. Omission, including absent or partial `dpu_config` blocks, preserves zero defaults. Runtime inventory and platform limits further bound accepted values.

Capacity comes from the effective deployment inventory: HBN demand is its base HBN count plus `S`. SF commitment is its base SF count plus `2*S + A_max + X` and additional direct SF demand, where `S` is the slot count, `A_max` is the endpoint limit, and `X` is independent generic headroom. Bridges, patches, and chains add no SFs. Without intercept bridging, commitment must fit inside `dpf.pf_total_sf_reserved`, the complete BF3/generic-BF4 pool. With intercept bridging, that setting is extra capacity added to the calculated commitment. With positive slots, the BF3/generic-BF4 generated pool must fit the deployment's operator-declared `max_sf_per_pf`. With zero slots this ceiling is ignored to preserve existing pool overrides. BF3 GB200 always emits its fixed 128-SF profile, and its commitment must always fit 128. Without intercept bridging, its commitment must also fit `pf_total_sf_reserved`. With intercept bridging, commitment plus the extra reserve must fit 128 whenever any of `S`, `A_max`, or `X` is positive. When all three are zero, the shared reserve is excluded from the 128-SF check to preserve existing overrides. This leaves the BF3 pool unchanged. GB200 does not provide the full shared reserve when commitment plus reserve exceeds 128. Commitment plus reserve must still not exceed `u32::MAX`. Each parent PF uses the same validated SF total. BF3 and GB200 use `PF_SF_BAR_SIZE=10` (1 MiB per SF). Both BF4 profiles use 14 (16 MiB per SF). Multiplying the generated pool or declared ceiling by that platform's per-SF BAR size gives the corresponding allocation in bytes. These values do not establish physical firmware or BAR support.

Astra preserves its fixed Weave and xplane services and ignores `dpf.pf_total_sf_reserved`. Its emitted pool is its effective inventory's existing commitment plus `2*S + A_max + X` and additional direct SF demand, with checked arithmetic. The topology-free base is 40 SFs; with intercept topology it is `17 + 2V`, where `V` is the number of VF entries selected by the configured intercept-bridging inventory. Without additional direct SF consumers, five slots, five endpoints, and two independent SFs therefore require 57 SFs without intercept topology. The full total must fit Astra's `max_sf_per_pf` whenever slots, headroom, or additional direct SF demand are positive. With `service_vpc_slot_count=0`, `max_active_service_vpc_interfaces_per_dpu=0`, `additional_managed_sf=0`, and no additional direct SF consumers, Astra retains its existing template and hash-derived identity. Fixed slot DHCP listeners remain included in `2*S`. Other direct consumers of declared local SF NADs outside service chains are supported and add one SF each. Namespace-qualified local references are counted during SDK initialization.

For the default non-intercept 16-VF inventory, BF3/GB200 omit hidden host PF1 and have 27 base SFs and 17 HBN interfaces. Generic BF4 retains PF1 and has 28 SFs and 18 HBN interfaces. Five slots and five endpoint reservations need 42 SFs on BF3 or 43 on generic BF4 before `X`. The shipping 30-SF pool rejects both. The following partial configuration uses 43 SFs, enough for both variants with `X=0`, only on qualified platforms:

```toml
[dpu_config]
service_vpc_slot_count = 5
max_active_service_vpc_interfaces_per_dpu = 5
allow_service_vpc_tenant_overlap = false
additional_managed_sf = 0

[dpf]
pf_total_sf_reserved = 43
```

Initialization validates every deployment's interface inventory and SF capacity before writing the BMC Secret or provisioning resources. With DPF enabled, startup validates both BF3 and its derived BF3 GB200 deployment even when no GB200 DPUs are present. With intercept bridging, positive `additional_managed_sf` enforces the GB200 limit on commitment plus reserve even with zero service slots, so BF3-only startup can fail. Only `S = A_max = X = 0` preserves the intercept reserve compatibility exception. Other validation and provisioning errors may occur after writes. Initialization does not roll back. Slots have no VPC binding, VNI, address, NSG, or activation label. Each fixed DHCP listener uses an SF NAD on its own bridge with IPAM disabled and explicit MTU 9,000. Service-pod NADs are separate platform resources: IPv4 uses DHCP CNI, and IPv6 uses static `nico-service-vpc-ipam`. Static provisioning does not authorize activation: the selected platform/firmware SF and BAR envelope and DPF bridge behavior must be qualified before canary admission. Verify the applicable address-family CNI runtime and NAD before admitting the canary. Qualify the complete attachment path before admitting other workloads. Astra uses the same IPv4 implementation and requires separate Astra platform qualification. Mixed sites must admit only service-capable target deployments. This inventory is family-neutral and does not enable an unqualified IPv6 path.

These settings are read at API startup. Drain affected instances before changing `service_vpc_slot_count`, `max_active_service_vpc_interfaces_per_dpu`, or `additional_managed_sf`, then reprovision their DPUs. A slot-count change also changes the HBN `nvidia.com/bf_sf` request and creates new HBN and DHCP DPUServiceConfiguration revisions through the existing `apply_node_effect` path, requiring their redeployment. Count changes can consume a fixed pool without changing the serialized flavor, so an unchanged flavor hash does not waive reprovisioning. Reducing a count does not reclaim active or terminating resources. Extension-service reconciliation keeps higher-index registration parents while retained endpoints reference them and keeps the registration out of `Ready`; after endpoint cleanup, it removes obsolete chains and interface parents in dependency order. NICo does not prune obsolete fixed slot `DPUServiceInterface` parents or slot NADs. Retain both until every affected DPU has stopped using them. Then remove the obsolete resources, wait for finalizers, and verify dependent child deletion. Complete deployment-scoping migration before networked activation. Scoped initialization deletes selector-free ServiceInterface parents and waits for finalizers. The ten-minute diagnostic does not permit proceeding. Returning to unscoped mode requires stopping NICo, removing scoped parents, waiting for deletion, and restarting.

Astra consumes the global slot count, endpoint reservation, and independent headroom. When upgrading from a release that ignored those values for Astra, existing nonzero settings are a provisioning change even if the TOML is unchanged ([Astra parity issue](https://github.com/dsx-ai-factory/infra-controller/issues/9760)). Astra uses `DPUFlavorTemplate` rather than `DPUFlavor`. NICo does not detect template-only drift on provisioned Astra DPUs, so explicitly drain and reprovision them after changing slot counts, SF reservations, or direct SF demand.

When existing Astra DPUs lack newly configured slots, an empty family list and no service attachments do not hold deployment-owned HBN or DHCP updates. If the qualified DPF/CNI stack follows the [inspected DPF v30 bridge-validation path](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/internal/cni/dpf-ovs-cni/plugin/plugin.go#L353), an unassigned `Ready` host can pass the currency check before its new slot bridges exist because the check does not compare Astra templates. Automatic hold release can then leave the replacement DHCP pod unable to complete CNI ADD. This missing-slot-bridge risk does not apply when `service_vpc_slot_count=0`.

Before the first Core startup publishes new slot-bearing Astra resources, set `dpf.dpu_service_sync_enabled=false` (default `true`) on every running replica, including predecessor binaries, and restart each replica, or stop every replica still using `true`. Start incoming replicas with synchronization disabled too. This startup-only, site-wide setting pauses background service synchronization for other deployments as well. Keep it disabled through explicit DPU reprovisioning and verification of installed inventory, mandatory-service convergence, and DHCP listener binding. Deliberate provisioning still releases its own required `NodeEffect` holds before readiness. After verification, restore the intended synchronization setting on every replica and restart Core.

Finish or stop any predecessor initialization, including restarts used to disable synchronization, before incoming publication. Prevent predecessor replicas from starting or restarting through reprovisioning and verification, or otherwise prevent their initialization from writing. Startup still reapplies HBN and DHCP configurations and the Astra `DPUDeployment` flavor-template reference with synchronization disabled. Verify those resources contain the intended incoming configuration before reprovisioning and during final verification.

Before publication, complete or recover any Astra provisioning or reprovisioning operation already using the predecessor template. Incoming Core can resume its persisted `WaitingForReady` state and release `NodeEffect` holds before new slot bridges exist, regardless of background synchronization. If publication has already overlapped such an operation, keep the host unavailable for allocation. Recover or explicitly reprovision it against the incoming template and verify installed inventory before returning the host to service.

Before publishing positive Astra slot inventory, configure the DPU agent to use compatible DHCP gRPC control, even with an empty Astra family list. The [DHCP rollout checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#rollout) describe transport prerequisites and DPU-local verification of listener binding after reprovisioning.

With DHCP gRPC control, the first populated Astra slot inventory can replace the whole DHCP listener generation, including host listeners. Overlapping predecessor and Astra-capable Core binaries can advertise explicit empty and populated inventories with identical TOML, causing repeated replacements if the Agent receives alternating responses. Prefer a non-overlapping Core cutover and keep registration writes quiesced until versions, configuration, and reconciliation converge.

Before deploying positive Astra slots, endpoint reservations, or independent headroom (`S`, `A_max`, or `X`), record and qualify its exact DPF/CRD version, DPU model, firmware, OS, HBN and Weave versions, `S`, `A_max`, `X`, calculated SF count, effective `max_sf_per_pf`, 16 MiB per-SF BAR sizing, total qualified BAR envelope, and generated template revision. Omission of `max_sf_per_pf` retains the accepted default of 126; qualify that effective ceiling or configure a different qualified ceiling. With slots, independent headroom, or additional direct SF demand positive, NICo validates calculated capacity against the configured ceiling but does not verify hardware qualification. An empty family list does not waive this SF/BAR prerequisite.

Keep Astra's `service_vpc_enabled_address_families` list empty on every Core replica while applying the slot and reservation configuration, completing scoped-interface cleanup, and explicitly reprovisioning the affected Astra DPUs. Verify their installed inventory before enabling Astra IPv4. Before declaring a family, complete the [stable platform release, raw NAD, and CNI checks](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#rollout), including binary installation, DHCP CNI DaemonSet readiness, and the daemon socket on every eligible DPU node. Keep registration writes quiesced until every replica uses the same configuration and registration reconciliation converges.

Before enabling Astra IPv4, record the raw NAD identity and configuration, CNI plugin versions, DHCP daemon and socket contract, and 9,000-byte MTU. Exercise fixed-slot creation, reprovisioning, CNI ADD/DEL, local DHCP, HBN traffic, controller restart, finalizer cleanup, and rollback on Astra hardware. Generic BF4 evidence does not qualify Astra. Astra IPv4 qualification does not qualify IPv6. Complete separate IPv6 platform and attachment-path qualification before enabling that family.

Before rolling back to a release without Astra Service VPC support, stop new Astra activation by clearing its family list and restarting every Core replica without reducing slots or reservations. While still running compatible Core, detach the affected services and confirm endpoint and DPF cleanup. The predecessor rejects a nonempty Astra family list; clearing that list alone does not make rollback safe because a retained active routed Astra endpoint can fail the entire DPU-config RPC when the predecessor advertises zero Astra slots. After cleanup, roll back the Core binary and restart every replica with Astra's family list empty and the qualified predecessor provisioning configuration. Then explicitly reprovision affected Astra DPUs. Preserve shared NAD and CNI runtime resources while any deployment still has consumers; runtime removal follows the [disablement and downgrade procedure](https://github.com/dsx-ai-factory/infra-controller/blob/main/bluefield/charts/nico-dhcp-server/README.md#disablement-and-downgrade).

Endpoint cleanup before the binary rollback does not include Astra's fixed slot `DPUServiceInterface` parents or slot NADs. Retain those fixed resources through DPU reprovisioning. NICo does not prune obsolete fixed slot resources. After every affected DPU has stopped using them, remove only the obsolete Astra slot resources, wait for finalizers, and verify dependent child deletion.

Scoped cleanup applies to every `DPUServiceInterface` parent in `dpf-operator-system` whose `spec.template.spec.nodeSelector` is absent, regardless of its producer or activation state. Dynamic service-interface producers must populate this field with their required selectors from their first creation, including for dormant parents. [Milestone 07](https://github.com/dsx-ai-factory/infra-controller/issues/6123) owns this producer contract.

To use `embedded`, build a site-specific BFB with an explicit
`BOOTSTRAP_CA_PATH`. The build provides no repository or default CA fallback
for the dedicated embedded payload. Existing legacy artifact inputs remain
unchanged. It stages the source at `/opt/forge/embedded_forge_root.pem`.

This path is separate from `/opt/forge/forge_root.pem`, which the provisioning
environment must populate for `mounted`. NICo does not create that mount. Both
modes fail closed when their own bundle is absent or invalid. Changing this
setting affects the next DPU network boot or reprovisioning. It does not affect
host Scout boots or rewrite installed DPUs in place. The selected CA validates
the NICo API server certificate. This validation remains necessary even when
client-certificate authentication is not used.

### `NetworkSecurityGroupConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `max_network_security_group_size` | `u32` | `200` | Max expanded rules per NSG. |
| `stateful_acls_enabled` | `bool` | `true` | Allow stateful NSG creation and stateless-to-stateful updates, and enable supporting NVUE configuration on DPUs. When disabled, existing stateful NSGs remain editable but behave statelessly. |
| `policy_overrides` | `Vec<NetworkSecurityGroupRule>` | `[]` | Stateless site rules applied before tenant NSGs; add explicit return rules for bidirectional flows. See the [network security group manual](../../../../docs/manuals/networking/network_security_groups.md). |

### `FnnConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `admin_vpc` | `Option<AdminFnnConfig>` | — | FNN configuration for the admin network VPC (see [AdminFnnConfig](#adminfnnconfig)). |
| `common_internal_route_target` | `Option<RouteTargetConfig>` | — | Literal double-tag for internal tenant routes. `vni_self` is rejected because this value has no single VPC owner. |
| `additional_route_target_imports` | `Vec<RouteTargetConfig>` | `[]` | Literal route targets imported on DPU VRFs. `vni_self` is rejected because these values have no single VPC owner. |
| `routing_profiles` | `HashMap<String, FnnRoutingProfileConfig>` | `{}` | Named per-VPC routing profiles (see [FnnRoutingProfileConfig](#fnnroutingprofileconfig)). |
| `use_vpc_vrf_loopback` | `bool` | `false` | Whether IPs are allocated for VPC loopbacks. When false, the VPC loopback pool is unused and no VPC/VRF loopback IP is sent to the DPU. |

### `AdminFnnConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | required | Enable FNN for the admin VPC. |
| `l3_only` | `bool` | `false` | When `enabled = true`, route the host-facing PF without the admin L2VNI, bridge attachment, VLAN SVI, or VRR. Retain host IP allocations, subnet masks, configured gateway prefixes, and per-host EVPN routes. |
| `vpc_vni` | `Option<u32>` | — | Admin L3VNI; required when `enabled = true`. |
| `routing_profile` | `FnnRoutingProfileConfig` | effective profile defaults | Inline admin routing profile. |

Set `fnn.admin_vpc.l3_only = true` only after deploying DPU agents that support routed admin DHCP, static host routes, and IPv6 router advertisements. Changes require restarting Core and take effect as agents reconcile their configuration. The setting has no effect when admin FNN is disabled. It does not change admin address allocation to `/31` or `/127`. Hosts retain their existing on-link prefixes, so communication to remote hosts or services inside those prefixes is unsupported in this mode; required provisioning services must be reachable through the gateway. Existing segment VNI and SVI address allocations are retained for switching back to L2 mode.

### `FnnRoutingProfileConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `route_target_imports` | `Option<Vec<RouteTargetConfig>>` | — (effective `[]`) | Route targets imported into DPU VRFs for VPC routes. Each target can use a literal `vni` or `vni_self = true`. |
| `route_targets_on_exports` | `Option<Vec<RouteTargetConfig>>` | — (effective `[]`) | Route targets added to routes exported by the DPU. Each target can use a literal `vni` or `vni_self = true`. |
| `route_targets_on_exports_by_prefix` | `Option<Vec<PrefixRouteTargetConfig>>` | — (effective `[]`) | Additional targets on already eligible type-5 exports whose prefix matches a rule. Every matching rule contributes targets. Refer to [conditional export targets](#conditional-export-targets). |
| `internal` | `Option<bool>` | — (effective `false`) | Whether the profile uses internal VNI allocation. This property cannot be overridden on a VPC. |
| `tenant_prefix_overlap_eligible` | `bool` | `false` | Base routing profile opt-in for [tenant prefix overlap checks](#tenant-prefix-overlap-checks). This setting cannot be overridden on a VPC. |
| `leak_default_route_from_underlay` | `Option<bool>` | — (effective `false`) | Leak the default route from the underlay/default VRF into tenant VRFs. Do not enable this for an address family whose effective `site_fabric_null_routes` contains `/0`; the imported default has a better administrative distance than the equal-prefix blackhole. |
| `leak_tenant_host_routes_to_underlay` | `Option<bool>` | — (effective `false`) | Leak tenant host routes into the underlay/default VRF. |
| `tenant_leak_communities_accepted` | `Option<bool>` | — (effective `false`) | Honor route-leak communities sent by the tenant host OS. |
| `accepted_leaks_from_underlay` | `Option<Vec<PrefixFilterPolicyEntry>>` | — (effective `[]`) | Specific underlay/default VRF prefixes allowed to leak into tenant VRFs. Routing only; does not affect ACLs. |
| `allowed_anycast_prefixes` | `Option<Vec<PrefixFilterPolicyEntry>>` | — (effective `[]`) | IPv4 or IPv6 prefixes that tenant hosts are allowed to announce to the DPU as anycast routes. |
| `access_tier` | `Option<u32>` | — (effective `0`) | Routing profile access tier. Lower values grant broader access. This property cannot be overridden on a VPC. |

Unset properties retain presence information so a VPC's inline
`routing_profile_overrides` can inherit them. After the named profile and VPC
override are combined, properties still unset use the effective defaults above.

### RouteTargetConfig

The following table describes the route-target settings:

| Field | Type | Default | Description |
| ----- | ---- | ------- | ----------- |
| `asn` | `u32` | `0` | Autonomous System Number component of the BGP route target. |
| `vni` | `Option<u32>` | — (effective literal `0`) | Literal route-target local-administrator value. This is not validated as a VXLAN VNI, and zero is valid. |
| `vni_self` | `bool` | `false` | Use the current VPC's allocated L3 VNI as the route-target local administrator. This is mutually exclusive with `vni`. |

A two-byte ASN permits a four-byte local administrator. A four-byte ASN permits only a two-byte local administrator, so `asn` and the resolved local administrator cannot both exceed 65535.

`vni_self` ([issue #7232](https://github.com/dsx-ai-factory/infra-controller/issues/7232)) is supported in `route_target_imports`, `route_targets_on_exports`, and nested `route_targets_on_exports_by_prefix[].route_targets`, including VPC `routing_profile_overrides`.

The following example derives an imported route target from the current VPC:

```toml
route_target_imports = [
    { asn = 429000000, vni_self = true },
]
```

Core preserves the symbolic value in site configuration, persisted VPC overrides, and VPC configuration responses. `VpcEffectiveRoutingProfile` and DPU network configuration contain a concrete `vni` and `vni_self = false`.

Core rejects conflicting or unencodable literals during site configuration loading or VPC mutation. If a symbolic target becomes unencodable after substituting the allocated VPC VNI, Core rejects VPC creation, routing-profile changes, and updates supplying `routing_profile_overrides`. DPU-configuration requests also fail instead of truncating the value. Retained VPC reads, updates that omit `routing_profile_overrides`, and inactive-VNI releases omit the incompatible effective profile instead.

Deploy the supporting Core version before allowing clients to submit `vni_self`. Existing DPU agents remain compatible with `vni_self` in top-level `route_target_imports` and `route_targets_on_exports` because Core sends the concrete field-2 value. An older Core can ignore field 3 and interpret an absent field 2 as zero. Before downgrading Core, replace persisted symbolic overrides with concrete route targets and remove symbolic values from site configuration. REST support belongs to a later deployment phase.

### Conditional Export Targets

`route_targets_on_exports_by_prefix` applies additional route targets to selected FNN EVPN type-5 exports in the VPC's own VRF. It preserves the native `<datacenter_asn>:<vpc_l3_vni>` target, unconditional `route_targets_on_exports`, and any configured `common_internal_route_target`. A nonmatching route retains its ordinary export policy. Existing `dpu_to_evpn` suppression still applies.

Each `PrefixRouteTargetConfig` entry has the following fields:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `prefix` | `IpNet` | **required** | IPv4 or IPv6 CIDR. RPC conversion and rendering clear host bits, so `192.0.2.7/24` matches `192.0.2.0/24`. |
| `match_type` | `"ge"`, `"le"`, or `"exact"` | `"ge"` | Every match requires containment in `prefix`. `exact` selects only that prefix; `ge` selects it and every contained more-specific prefix; `le` selects contained prefixes through `max_prefix_length`. |
| `max_prefix_length` | `Option<u32>` | Family width for `le` | Accepted only with `le`, inclusively between the configured prefix length and 32 (IPv4) or 128 (IPv6). Explicit zero is valid only for a `/0` rule with `le`. |
| `route_targets` | `Vec<RouteTargetConfig>` | **required, nonempty** | Literal and symbolic targets follow the existing RT encoding contract. A present `vni` conflicts with `vni_self = true`, including literal zero. |

The following example configures conditional export targets:

```toml
[fnn.routing_profiles.EXTERNAL]
route_targets_on_exports_by_prefix = [
    { prefix = "0.0.0.0/0", match_type = "exact", route_targets = [{ asn = 64512, vni = 50000 }] },
    { prefix = "192.0.2.0/24", route_targets = [{ asn = 64512, vni_self = true }] },
    { prefix = "10.0.0.0/16", match_type = "le", max_prefix_length = 24, route_targets = [{ asn = 64512, vni = 50001 }] },
]
```

A default route with `exact` selects only `/0`. With omitted matching, it selects every eligible prefix in its address family. The bounded `le` example selects `10.0.0.0/16` through contained `/24` routes, excluding covering supernets and `/25` routes. Omitting the maximum on `le` selects the same prefixes as `ge`.

Overlapping rules accumulate the union of their targets. Entry order, target order, and duplicate targets do not change routing behavior. The renderer groups prefix matches by concrete route target within each VPC and address family, using one prefix list and continuing action per distinct target. Within each list, matches with the same canonical prefix and effective maximum length are deduplicated only during rendering. Sequence 65535 is reserved for an unconditional permit. Each effective profile permits at most 256 configured prefix/route-target pairs across IPv4 and IPv6 combined, counted before grouping. Repeated configured pairs also count. A single rule with 257 targets exceeds the limit. The same limit applies to site TOML and VPC overrides, and the DPU agent checks received profiles against it. Missing or empty targets, invalid prefixes, unknown modes, irrelevant or out-of-range maxima, and unencodable RTs are rejected. Named and configured admin profiles are validated at Core startup. Nested `vni_self` targets resolve per VPC and are checked again after resolution. Effective responses and DPU configuration contain only concrete targets.

A VPC's omitted property inherits the named profile. In stored override JSON, a present array replaces the entire inherited array. An empty array (`[]`) clears it. Core gRPC uses an optional `PrefixRouteTargets` message instead: a present message replaces the inherited list with its `values`, and a present empty message clears it. This does not change omission semantics for an entire update's `routing_profile_overrides`. Any nonempty conditional export list prevents isolated tenant-prefix reuse. During contraction checks, retained matches can lose rules or targets. Changed prefix matches and newly added targets are rejected when safety cannot be proved.

For legacy NVUE startup-file updates, the DPU agent rejects final NVUE YAML larger than 10 MiB (10,485,760 bytes) after merging supplemental configuration, except during forced admin-network replacement. This limit covers baseline configuration, all VPCs rendered on the DPU, and supplemental content. Rejection occurs before changing NVUE files and retains any previously active NVUE configuration. Core acceptance of profiles or overrides does not guarantee that the combined document fits this limit. When `use_admin_network` is true and the existing startup file is larger than 1 MiB (1,048,576 bytes), the agent forces replacement. The agent skips byte-size checks on the replacement and comparison with the old file. The replacement can exceed 10 MiB. The 256-pair limit per effective profile still applies. This byte-size check does not apply to REST updates. NVUE can still reject a submitted configuration.

These rules do not originate routes, permit host announcements, select tenant-interface host routes automatically, or configure receiving VRFs. Host announcements use the effective VPC profile's `allowed_anycast_prefixes` or, when present, an interface profile's list filtered to prefixes contained in the VPC list. When the VPC list has no IPv4 entries, IPv4 instead uses the deprecated `anycast_site_prefixes` list regardless of the interface profile. IPv6 has no site-prefix fallback. Matching routes admitted through the IPv4 fallback can receive conditional export targets.

Core configuration changes require an API restart. Accepted VPC override updates take effect through normal DPU reconciliation. Upgrade Core and all applicable DPU agents to a release containing this property before enabling it: older agents and older Core can ignore the added protobuf fields. REST exposure is a separate follow-up. Before downgrading to a version without the property, remove it from configured profiles and replace persisted override definitions with this property omitted, preserving other needed overrides. Setting this property to `[]` clears its rules but retains the JSON field. Removing its tags can withdraw reachability from VRFs that import only those targets.

### SitePrefix retirement and admission

Authoritative Core reconciles `site_fabric_prefixes` at startup. Removing a
configured operator root marks it `Deleting`. The SitePrefix controller physically
removes that root after no child requires its coverage. Exact VpcPrefix parentage
takes precedence over containment; a legacy VpcPrefix without parentage retains every containing
operator root, including through soft deletion until hard deletion.
A VPC-attached direct NetworkPrefix retains every containing retiring operator
root unless a `Ready` operator root fully contains that prefix. Ready replacement
coverage lets the old root retire while the direct segment remains usable.
If the replacement later retires without another Ready covering operator root,
the direct prefix retains it until the segment is hard-deleted or Ready operator
coverage is added or restored, including while the segment drains.
Tenant-managed roots and roots covering only part of the direct prefix
cannot substitute for operator coverage.

Re-adding a root before physical removal restores its existing ID to `Ready`.
Re-adding it afterward creates a new ID. Consumers that store SitePrefix IDs must
reconcile this as resource replacement, not an update to the deleted ID. The REST
SitePrefix inventory publication and retirement work is tracked in
[PR #8246](https://github.com/dsx-ai-factory/infra-controller/pull/8246); the legacy
Site Config importer consumes CIDRs rather than Core SitePrefix IDs.

A VpcPrefix request omitting `site_prefix_id` selects a unique containing operator
root, which must be `Ready`. Retiring roots still participate in that selection,
so overlapping retained roots remain ambiguous. Once an unused retired root is
removed, it no longer prevents selection of its replacement roots. Direct segments
covered by Ready replacement roots do not delay that removal. An explicit
`site_prefix_id` selects its parent directly and still requires `Ready`, containment,
and the applicable tenant-ownership and VPC-virtualization checks. An omitted ID
prefers a unique containing operator root even when the tenant also owns a
containing root. If no operator root contains the request but a root owned by the
VPC's tenant does, omitting `site_prefix_id` returns `FailedPrecondition` with a
request to select that tenant root explicitly. If neither contains the request,
the configured-range and rootless admission rules below apply.

On replicas with nonempty `site_fabric_prefixes`, a direct `Tenant` segment also
requires at least one persisted, `Ready`, containing operator root for each
prefix. Multiple containing roots are permitted because direct prefixes have no
exact SitePrefix parent. `Underlay` and `HostInband` paths retain their distinct
infrastructure admission rules.

On replicas with nonempty `site_fabric_prefixes`, a VpcPrefix request omitting
`site_prefix_id` or a direct `Tenant` prefix inside the configured range returns
`FailedPrecondition` if no persisted operator root covers it. Explicit VpcPrefix
attachments follow the parent checks described above. This prevents stale
configuration from reopening retired space and also applies to newly configured
roots before authoritative Core has persisted them. Reconcile added roots on authoritative
Core before serving requests that use them on other replicas, including listen-only
replicas.

With an omitted ID and no containing operator or VPC-tenant root, a VpcPrefix
outside the configured range returns `InvalidArgument`. Out-of-range direct
`Tenant` prefixes also return `InvalidArgument`. Sites with an empty
configured list retain supported rootless VpcPrefix admission outside persisted
operator roots and the requesting tenant's roots.

Before enabling configured ranges, inspect the `network_vpc_prefixes` database
rows whose `site_prefix_id` is NULL, without excluding soft-deleted rows.
Each remaining row must have exactly one containing operator root after
reconciliation; account for persisted retiring roots as well as proposed ranges.
For missing or ambiguous parentage, choose proposed ranges that provide exactly
one containing root, or drain and delete the VpcPrefix through the API and wait
for physical removal. Removing a persisted root from configuration only retires
it; an unparented VpcPrefix still retains every containing retired root.

Remediate existing rows while the API is serving. Then stop serving requests on
all empty-list replicas and repeat the database inspection before restarting.
For the `nico-api` Helm chart, set its `replicas` value to `0`
(`nico-api.replicas` through the umbrella chart) and wait for all API pods to stop
before final inspection or configuration changes; keep it at zero while applying
the configuration. Configuration updates can restart pods through Helm's
`checksum/config` annotation or, when installed, Reloader.
If the final inspection or startup preflight reports missing or ambiguous
parentage, restore service with the old configuration to remediate it, then
repeat the stop and inspection. Start one authoritative Core replica with the
updated configuration first so reconciliation and lineage backfill succeed
before restarting other replicas with the same configuration. Resume service only
on replicas with the updated configuration that have passed startup preflight.
Keep empty-list replicas stopped throughout the final inspection and restart:
an empty-list replica can otherwise admit another rootless VpcPrefix outside the
new ranges, causing authoritative and listen-only startups to fail lineage
preflight. Stopping requests prevents new admissions but does not repair existing
lineage.

When upgrading from Core binaries without the persisted-coverage checks, finish
the binary upgrade on every replica before changing fabric-prefix configuration.
An already-running older binary does not enforce these checks.
See [issue #8538](https://github.com/dsx-ai-factory/infra-controller/issues/8538)
for the unused-root replacement failure these checks address.

### SitePrefix isolation rules

Core includes current configured `site_fabric_prefixes` and retained tenant-managed
SitePrefixes in the legacy DPU `site_fabric_prefixes` input. Duplicate, contained,
and adjacent prefixes are combined only when the resulting list covers exactly
the same addresses. This legacy list is sorted by address family, address, and
prefix length. Logical SitePrefix records and their ownership are unchanged.

An empty configured `site_fabric_prefixes` list contributes no operator roots;
it does not remove retained tenant-managed SitePrefixes from the legacy list.
A site with neither configured nor tenant roots sends an empty legacy list.
Including a root in this field alone does not prove isolation on an older agent.

FNN uses the separate `site_fabric_null_routes` response field. When the setting
is omitted, Core includes configured roots, every retained tenant root, and
retiring operator roots retained by exact VpcPrefix references, contained
VpcPrefixes without parentage, or contained VPC-attached direct NetworkPrefixes.
Direct prefixes retain retiring roots while their segment exists and no Ready
operator root fully covers them. Adding or restoring that coverage releases the
retiring roots without deleting the segment.
Soft deletion alone does not end operator-root retention.
These routes are reduced to their minimal exact union and sorted by CIDR string.
The anonymous `Version` RPC keeps its existing operator-route output: configured
and retained operator roots, without tenant-managed SitePrefixes. Its
`RuntimeConfig.site_fabric_null_routes` field is not a complete audit of DPU
isolation routes. Use `GetManagedHostNetworkConfig` to inspect the tenant-inclusive
FNN response; built-in RBAC restricts that RPC when `bypass_rbac` is false.

An explicit `site_fabric_null_routes` list is not augmented with either kind of
retained root. Its distinct boundaries are preserved, including nested and
adjacent entries. Under mutual isolation, new tenant roots must be covered by one equal or broader
explicit route; several narrower routes do not qualify. Uncovered creation
returns `FailedPrecondition` without persisting the root or its history.
Startup applies the same coverage check to every retained tenant root, including
unused roots and roots in `Deleting`, even when `tenant_prefix_overlap_enabled`
is false and no VpcPrefixes overlap.
An explicit empty list therefore blocks new tenant roots and prevents startup
while any tenant roots remain. Every FNN DPU response, including an Admin-only
response, repeats this check against retained roots, so a root admitted by
another Core replica cannot silently lose coverage under a different explicit
override. ETV responses do not apply this FNN coverage check. Version still
reports the explicit override without checking tenant coverage, so operators
can inspect it. Existing create retries still return their root.

With `vpc_isolation_behavior = "open"`, DPUs install no isolation routes. Tenant
creation, startup, and DPU responses therefore do not require explicit-route
coverage in this mode; an explicit empty list remains valid with retained roots.

To recover startup or FNN configuration serving after an override loses coverage,
restore an explicit list that covers every retained tenant root, or omit
`site_fabric_null_routes` to inherit them, then restart the affected Core replicas.
Requesting deletion does not remove a retained root from the check. Recovery
does not require manual database edits.

Older Core versions can create tenant roots without checking an explicit
null-route override. If old and new API processes overlap during an upgrade,
an old process can create an uncovered root after the new process passes its
startup check. New FNN responses then fail the coverage check.

For mutual-isolation sites using an explicit override, prevent that sequence
with the existing tenant quota:

1. Set `max_site_prefixes_per_tenant = 0` on every API process and finish restarting
   or draining the processes and requests using the previous setting. This
   blocks new tenant roots while preserving unchanged creation retries.
2. Check that every explicit override covers all retained tenant roots, or omit
   `site_fabric_null_routes` to inherit them.
3. Upgrade every API process before restoring the tenant quota. If returning to
   an older version, keep creation blocked while versions overlap.

This creation freeze is unnecessary when the old API and its requests are fully
stopped before the new API starts, or when null routes are inherited. Setting
`tenant_prefix_overlap_enabled = false` does not block SitePrefix creation.
This procedure addresses explicit-override coverage, not readiness. Upgrading
from an API that does not render tenant prefixes also requires the drain
described below, even when null routes are inherited.

`max_site_prefix_isolation_rules` limits the compacted legacy list when creating a
tenant-managed root. It defaults to `64` and accepts integers from `0` through
`64`; configuration loading rejects other values. Changes require restarting
Core. Under mutual isolation, zero blocks new roots. Open isolation does not
enforce this limit. The initial ceiling is an operational restriction,
not an FNN null-route count or a hardware-capacity guarantee. Retiring operator
roots and explicit null-route overrides are excluded from the count. Raising
the ceiling requires the qualification tracked
by [#3902](https://github.com/dsx-ai-factory/infra-controller/issues/3902).
The separate `max_site_prefixes_per_tenant` quota still counts logical tenant roots.

If existing use exceeds a lowered limit, new roots are rejected even when adding
one would compact the list below that limit. Existing roots continue to render,
and a retry using an existing ID and unchanged immutable fields still returns
that root. Core reports `ResourceExhausted` with the current, proposed, and maximum
legacy input counts for rejected creation. Exceeding the limit does not itself
block startup or truncate either DPU input. New tenant roots intersecting a configured
`deny_prefixes` entry are rejected with `InvalidArgument`.

Tenant roots remain included in every retained lifecycle state, including
`Deleting`, even when `tenant_prefix_overlap_enabled` is false. New tenant roots start
in `Provisioning` and cannot be used for new VpcPrefixes until they become `Ready`.
Under `mutual_isolation`, `nico-api` requests a network configuration update for
hosts assigned to Instances or still able to serve tenant traffic. The readiness
controller waits for every DPU in each affected host's topology to acknowledge
the current host network configuration version before marking the root `Ready`.
Missing acknowledgements leave the root `Provisioning`. Retries and API restarts
resume that wait without repeatedly changing the target versions.

If a host's network configuration changes during creation, `CreateSitePrefix`
can return `FailedPrecondition` with a message asking the caller to retry. The
transaction rolls back the new root and every version update; retry the request.

An unavailable DPU on any affected host can keep new tenant prefixes waiting.
The controller logs `Waiting for SitePrefix DPU acknowledgements` with the
`site_prefix_id`, the first blocking `host_machine_id`, its
`network_config_version`, and `isolation_requested_at`. The latest handler result
is also stored in `site_prefixes.controller_state_outcome`; it is not exposed
through the SitePrefix RPCs or CLI. Restore the missing DPU acknowledgement
instead of changing the prefix to `Ready` manually. An unrelated host network
update can extend the wait because readiness checks the current version.

Ordinary waits check acknowledgements without the routing lock. Before marking
a prefix `Ready`, the controller takes the shared routing lock and checks again.
The initial request still scans affected hosts and updates their versions while
holding the exclusive routing lock, which blocks DPU configuration requests.
The duration of that work needs qualification at the site's fleet size.

Idle hosts do not delay readiness. A later Instance assignment receives the retained
tenant prefixes with its network configuration. With `open`, the controller marks
the root `Ready` without refreshing host versions or waiting for isolation
acknowledgements. `vpc_isolation_behavior` is selected at installation; changing
an existing site from `open` to `mutual_isolation` is not supported and does not
restart readiness for prefixes already marked `Ready`.

Retiring operator roots are excluded from the legacy input but remain in inherited
FNN null routes while their children require their coverage, following the
[retention rules](#siteprefix-retirement-and-admission).

Before starting an API with this readiness controller, every API process serving
DPU configurations must include the tenant-prefix rendering added in
[#6388](https://github.com/dsx-ai-factory/infra-controller/pull/6388).
For a direct upgrade from an API without it, such as `v2.2.0-rc.8`, stop the old
API processes and drain their requests before starting the new API. The Helm
`RollingUpdate` deployment does not enforce this ordering, even with one
replica. Otherwise, an old API can return a new network version
without its tenant-prefix protection, and its DPU acknowledgement can incorrectly
satisfy readiness. Setting the tenant quota to zero does not prevent recovery of
existing `Provisioning` roots and is not sufficient for this upgrade.

An API such as `v2.2.0-rc.8` can have cached wildcard queries on `site_prefixes`.
Adding `isolation_requested_at` and `controller_state_outcome` can make those
queries fail until the old API's connections or process are replaced. Stopping
the old API before migrations avoids this additional error window.

Deleting a tenant root still keeps its CIDR, quota slot, and protection until final
removal. The retirement work in
[#3894](https://github.com/dsx-ai-factory/infra-controller/issues/3894) requires proof
that learned routes have been withdrawn; a configuration acknowledgement alone
does not provide that proof.

### Tenant prefix overlap checks

`tenant_prefix_overlap_enabled` defaults to `false`. When set to `true`, NICo
checks whether two `VpcPrefix` records may reuse the same CIDR. It does not
permit direct `NetworkPrefix` reuse or change the database constraints.

An overlapping `VpcPrefix` pair is eligible only when all of these conditions
are true:

- The requested and existing CIDRs are identical, the existing `VpcPrefix` is
  not deleted, and the `VpcPrefix` records belong to different VPCs. The VPCs
  may belong to the same tenant and share one tenant-managed `SitePrefix`.
- Both VPCs use FNN and have distinct `status.vni` values. Each VPC owns exactly
  one VNI allocation across the internal and external pools, matching
  `status.vni`. A retained previous allocation makes the VPC ineligible.
- Each `VpcPrefix` is linked to a tenant-managed, `DatacenterOnly` `SitePrefix`
  owned by its VPC tenant and containing the `VpcPrefix` CIDR. The requested
  `SitePrefix` must be `Ready`; the existing `SitePrefix` may be `Ready` or
  `Deleting`.
- Site-wide `vpc_isolation_behavior` is `"mutual_isolation"`.
- `site_global_vpc_vni` and `common_internal_route_target` are unset, and
  `additional_route_target_imports` is empty, so they cannot bridge the VPCs.
- The deprecated site-wide `anycast_site_prefixes` list is empty.
- `dpu_config.service_vpc_slot_count` is zero. Service-VPC attachments have not
  been qualified for overlapping prefixes; enabling overlap with reserved
  service-VPC slots fails startup.
- Each resolved FNN profile, after applying its VPC overrides, has
  `tenant_prefix_overlap_eligible = true` and `internal = true`; has no import
  or export route targets; disables default-route leakage, tenant-host-route
  leakage, and tenant leak communities; and has no accepted underlay leaks or
  allowed anycast prefixes.

The FNN renderer falls back to `anycast_site_prefixes` for IPv4 when the profile
has no IPv4 `allowed_anycast_prefixes`. The IPv6 list has no such fallback.
The [chart's default configuration](../../../../helm/charts/nico-api/files/carbide-api-config.toml)
sets `anycast_site_prefixes = ["0.0.0.0/0"]`; a site using that default must
override it with `[]` to meet the overlap requirements.

For an overlapping prefix, `CreateVpcPrefix` locks the participating VPCs
until its transaction ends. Concurrent VNI changes or VPC deletion must wait,
including for a VPC owned by another tenant.

The gRPC `CreateNetworkSegment` handler, when a VPC is specified, and
`AttachNetworkSegmentToVpc` reject any direct prefix that overlaps a `VpcPrefix`,
regardless of the site gate. The gRPC `CreateVpcPrefix` handler considers prefixes
on attached segments. It can
adopt only direct Tenant segment prefixes in the same VPC that are not already
linked to a `VpcPrefix`; every other direct `NetworkPrefix` overlap on an
attached segment is rejected. An unattached `CreateNetworkSegment` request can
overlap a globally scoped `VpcPrefix`, but rejects overlap with a VPC-scoped
`VpcPrefix` regardless of the site gate. A later VPC attachment rejects either
overlap. Every `CreateNetworkSegment` request takes the overlap transaction lock
until its transaction ends, including requests without a VPC.

Networks seeded from the site configuration retain their existing allowance to
overlap a globally scoped `VpcPrefix`, even when `vpc_name` attaches them to a VPC.
They still reject overlaps with VPC-scoped prefixes.

With `tenant_prefix_overlap_enabled = true`, peering creation, `VpcPrefix`
creation, and VPC virtualization changes that add imports also check each
affected receiver's local and imported prefixes. Core returns `InvalidArgument`
if a change would make one VPC receive overlapping address space from different
VPCs. Direct peer imports follow the renderer, including its independent VNI
imports; there are no transitive peer imports. Prefixes awaiting removal still
count. These writers also check the combined networks of each affected Instance,
including Instances waiting for their network segments and pending replacements.

VPC routing-profile changes check the affected tenant-serving FNN interfaces. Allocated Instances remain relevant even before their controllers leave Admin networking, including while waiting for network segments. Pending networks and deleting Instances not yet in the controller's return-to-Admin state also count. Core rejects unsafe routing-profile changes on these paths with `FailedPrecondition`, even before duplicate CIDRs exist. A VPC that owns retained overlapping tenant prefixes must also preserve routing isolation, even without Instances. Other unused definitions remain editable. Metadata updates, unchanged stored routing policy, and proven restrictions do not take the overlap transaction lock unless a concurrent update changes the policy they replace. With overlap enabled, `UpdateVpc` can return `FailedPrecondition` if the VPC changes while the request waits for its row lock. With overlap disabled, requests without `if_version_match` instead use the latest locked record and repeat any needed routing-policy checks. Explicit version conditions still apply in either mode.

Instance allocation and network expansion check all VPCs used by the requested, current, and pending networks together, including their direct peer imports. An Instance must not connect to overlapping address space from different VPCs, even when those VPCs are otherwise isolated. Core returns `InvalidArgument` for that conflict. With overlap enabled, allocation and network expansion also check the effective FNN routing policy before duplicate CIDRs exist. Network expansion requires an eligible resolved routing profile and safe site-wide policy. NSG permits and stateful egress do not participate in overlap admission: FNN isolation is enforced by routing blackholes, which ACL policy cannot bypass.

New prefix reuse requires coverage from the explicit `site_fabric_null_routes`
configuration when present. When omitted, the participant tenant-managed
SitePrefixes supply inherited coverage even outside configured operator ranges.
Retained-state validation uses all retained tenant roots and retiring operator
roots, matching the routes sent to FNN. Retiring operator roots do not authorize
new reuse. An explicit empty list disables tenant prefix reuse.

When `tenant_prefix_overlap_enabled = false` but another VPC still uses the same addresses, Instance allocation and network expansion return `InvalidArgument`. Prefixes being deleted still count. Metadata edits and removal of unchanged interfaces remain available. A request cannot replace a pending network update. Requests that need admission take the overlap transaction lock before resource locks, including when the gate is off. A waiting Instance update reloads its dependencies but keeps its original configuration version. If that version changed, the request returns `FailedPrecondition`.

With the gate off, peering and VPC virtualization changes also reject new imports of overlapping address space involving a tenant-managed `VpcPrefix`. Existing imports and nonexpanding changes remain available. Unsafe routing-profile changes are rejected where the VPC owns retained overlapping tenant prefixes or an affected Instance can reach that duplicate address space.

Core checks retained prefixes, peer imports, Instance networks, and effective
FNN policy before starting controllers or the API listener, including with
`listen_only = true`. Startup network seeding and Admin VPC attachment check
their changes before committing. An unsafe retained configuration fails startup.
Tenant DPU configuration requests also check their retained networks before
returning tenant interfaces. Admin-only responses skip the per-Instance network
checks; under mutual isolation, every FNN response still checks explicit
null-route coverage for all retained tenant roots.
With overlap enabled, the policy checks apply to every retained FNN network on
a DPU Instance, even before duplicate prefixes exist.
These checks coordinate with admission writers through the same transaction
lock. DPU configuration requests share the read lock with each other.
A routing writer holding the exclusive lock blocks configuration requests
across the site until its transaction ends.

With overlap disabled, the retained VPC routing checks apply only to
overlaps involving a tenant-managed `VpcPrefix`. Overlaps between existing
operator-managed or rootless prefixes do not activate them. This preserves
existing configurations, including Admin networks, without weakening the
checks on tenant-managed prefixes retained after disabling overlap. Explicit
null-route coverage for retained tenant roots is required under mutual
isolation, even without duplicate VPC prefixes.

Turning off the site or profile admission opt-in does not invalidate safely
isolated existing networks. Prefixes and their tenant-managed SitePrefixes may
be deleting while routes drain, but routing isolation, VNI ownership, and
effective policy must remain safe. See
[#5116](https://github.com/dsx-ai-factory/infra-controller/issues/5116) for the
startup and writer checks, following the
[peering and policy checks](https://github.com/dsx-ai-factory/infra-controller/issues/5114)
and [Instance admission](https://github.com/dsx-ai-factory/infra-controller/issues/5115).

### VPC Peering Deletion

For operator procedures, refer to the
[peering deletion guide](../../../../docs/manuals/vpc/vpc_peering_management.md#deleting-vpc-peering-connections)
and the
[upgrade stop-and-drain procedure](../../../../docs/manuals/upgrade.md#upgrades-that-introduce-asynchronous-peering-deletion).

`DeleteVpcPeering` starts permission removal. `FindVpcPeeringsByIds` reports
`VPC_PEERING_STATE_DELETING` until every affected DPU acknowledges the new
managed-host network configuration. During that wait, FNN and ETV responses
omit the peer's prefix permissions; FNN also omits its VNI import. Inventory and
overlap admission still include the peering. Repeated deletion requests resume
the same wait without requesting another network update.

If a receiver changes or disappears during the initial network update,
`DeleteVpcPeering` returns `FailedPrecondition` naming the host and asking the
caller to retry. The request rolls back every tentative host update and leaves
the peering active. Retry the deletion request.

`DeleteVpc` returns `FailedPrecondition` while any peering remains, including a
deleting peering. Delete the peerings and wait for them to disappear from
inventory before deleting either VPC. The VPC retains its VNI allocation until
VPC deletion succeeds. The explicit operator operation `ReleaseVpcInactiveVni`
has its own verification and operational-hold requirements; peering deletion
does not replace them.

An unavailable DPU can keep a peering deleting indefinitely. The controller logs
the host and expected network version and stores the wait reason in
`vpc_peerings.controller_state_outcome`. Restore the DPU and let it acknowledge
the configuration; `DeleteVpcPeering` never treats a missing receipt as success.

Before starting an API with this deletion behavior, stop every API process
without the peering deletion behavior added in
[#6917](https://github.com/dsx-ai-factory/infra-controller/pull/6917) and drain its
requests. Scale the API deployment to zero and wait for the old pods to exit
before starting the new version. The shipped Helm chart uses
`RollingUpdate`, which does not enforce this ordering, even with one replica. An old API can return a new network version while still
including a deleting peering's permissions. Its DPU acknowledgement can then
let the controller remove the peering too early.

Those old binaries also hard-delete peerings, so they are not a safe application
rollback. No intermediate release is required. The additive migration can run
while the outgoing API is live, with the existing possibility of cached
wildcard-query errors until its connections or process are replaced. The
stop-and-drain requirement applies before any new API process starts; stopping
the old API before migrations also avoids that additional error window.

### Stored Prefix Scope

`network_vpc_prefixes.overlap_vpc_id` and `network_prefixes.overlap_vpc_id` are
internal database fields, not API or configuration settings. `NULL` means the
row remains globally exclusive. Core sets a VPC ID only for a new IPv4
`VpcPrefix` using an eligible tenant-managed SitePrefix and routing profile,
with the site overlap gate enabled and the site-wide isolation policy described
above. An explicit `site_fabric_null_routes` override must cover the prefix.
Without an override, scope selection does not require containment in configured
operator ranges. Scope does not authorize overlap: pair admission still checks
effective route coverage and all other overlap requirements described above.
Generated, non-stretched Tenant linknets inherit that ID from their exact
parent. Direct segments remain global even when a VpcPrefix adopts them.

Existing rows and inserts from older binaries remain global. An older binary
can also create a global child beneath a scoped parent. Current routing
eligibility does not change either row's stored scope. Admission rejects a
conflict when either participant is global, including an attached global child.
Allocation and reported capacity use the same scope comparison: only a child
in a different non-null VPC scope can be ignored.

The four partial database exclusions protect global rows from each other and
scoped rows within the same VPC, including rows awaiting deletion. They do not
compare global rows with scoped rows or compare the two prefix tables. Writers
take the same overlap transaction lock and check those conflicts before
inserting. Generated Tenant linknets record their exact parent and scope in the
initial insert; adopting a direct segment does not change its global scope.
VPC-less, unparented networks retain their existing ability to overlap a global
VPC prefix, but cannot later attach to a VPC over that overlap. They cannot
overlap a scoped VPC prefix, even when the site admission flag is disabled.

### Prefix Overlap Database Cutover

The [#3892 cutover](https://github.com/dsx-ai-factory/infra-controller/issues/3892)
removes the two original global exclusions. It does not change existing scope
values or enable tenant prefix overlap. Before applying this migration:

1. Keep `tenant_prefix_overlap_enabled = false` on every outgoing API version
   that supports this setting. Wait for any previously enabled process and its
   requests to finish.
2. If the two prefix tables already have `overlap_vpc_id`, run this read-only
   preflight. Both counts must be zero, including rows awaiting deletion. If
   either count is nonzero, stop the upgrade and resolve it separately; do not
   clear or backfill scopes to pass the check.

```sql
SELECT 'network_vpc_prefixes' AS table_name, count(*) AS scoped_rows
FROM network_vpc_prefixes WHERE overlap_vpc_id IS NOT NULL
UNION ALL
SELECT 'network_prefixes', count(*)
FROM network_prefixes WHERE overlap_vpc_id IS NOT NULL;
```

If the columns do not exist yet, skip that query. The additive scope migration
creates them as nullable columns, so existing rows and writes from the old API
remain global. No intermediate API release is required.

Keep the flag false while deploying the migration and new binary, until every
old process and request has finished. With all scopes null and the flag off,
outgoing writes remain global and the retained global partial exclusions keep
rejecting same-table overlaps. The migration rebuilds full-table GiST indexes
for overlap lookups without their former exclusion semantics. It holds table
locks during that work and may wait for active transactions; new queries can
queue behind it. Concurrent traffic can deadlock with the migration, aborting
either the API request or the migration attempt. A failed migration rolls back
the whole file; the Helm migration Job restarts failed containers.
An upgrade that also adds the scope columns builds the exclusion indexes under
table locks as well.
Cached wildcard queries on the outgoing API's connections can still fail until
that API is replaced.

After cutover, the following structural check must return eight rows, all with
`convalidated = t`. Scope checks and the foreign key constrain each non-null
scope to its stored VPC and exact parent. Startup also validates runtime routing
policy.

```sql
SELECT conname, convalidated
FROM pg_catalog.pg_constraint
WHERE conrelid IN ('public.network_vpc_prefixes'::regclass, 'public.network_prefixes'::regclass)
  AND (conname LIKE '%overlap%' OR contype = 'x')
ORDER BY conname;
```

This database change is not site enablement approval. DPU isolation and the
[qualification work](https://github.com/dsx-ai-factory/infra-controller/issues/3902)
remain prerequisites. Disabling overlap does not remove duplicate data or make
an older binary safe to restore. The final operator rollout and rollback
procedure is tracked in [#3903](https://github.com/dsx-ai-factory/infra-controller/issues/3903).

### `VpcDefinition`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `organization_id` | `Option<String>` | — | Tenant organization that owns the seeded VPC. |
| `network_virtualization_type` | `VpcVirtualizationType` | **required** | Data plane used by the VPC. |
| `routing_profile_type` | `Option<String>` | — | Named FNN routing profile recorded on the seeded VPC. |
| `routing_profile_overrides` | `Option<VpcRoutingProfileOverrides>` | — | Unsupported for seeded VPCs. Any configured value causes startup to fail; inline overrides are accepted only by VPC creation or update requests. |
| `vni` | `Option<i32>` | — | Desired VNI; when absent, one is allocated. |

### `PrefixFilterPolicyEntry`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `prefix` | `IpNetwork` | **required** | IPv4 or IPv6 CIDR prefix accepted by a prefix-list policy. |

### `EwEthersConfig`

Legacy site files may still name this section `[dpa_config]` (accepted as an
alias) and may inline `mqtt_endpoint`, `mqtt_broker_port`, `hb_interval`, and
`auth`; those keys are migrated into `svpc` at load time with a deprecation
warning. Nest them under `[ewethers_config.svpc]` in new configurations.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enable Cluster Interconnect Network. |
| `svpc_enabled` | `bool` | `false` | Enable the SVPC path. Not mutually exclusive with `astra_enabled`. |
| `astra_enabled` | `bool` | `false` | Enable the Astra path. Not mutually exclusive with `svpc_enabled`. |
| `partial-multiplane` | `"enabled"` or `"disabled"` | `"enabled"` | Controls maintenance initialization for newly provisioned Astra planes. `"enabled"` initializes all planes in maintenance mode; `"disabled"` skips initialization, so planes will not be set in maintenance mode on provisioning. The setting does not impact runtime maintenance requests or observations. See [partial-multiplane maintenance](../../../../docs/manuals/dpf.md#site-wide-partial-multiplane-maintenance). |
| `subnet_ip` | `Ipv4Addr` | `0.0.0.0` | Base IPv4 address of the DPA overlay network. |
| `subnet_mask` | `i32` | `11` | IPv4 CIDR prefix length (0–32) for the DPA overlay network; also sets Weave `underlayConfigMapData.overlayNetworkPrefixLength` in the generated `DPUServiceConfiguration`. If weave is configured, it uses the default `11` when this field or the entire `ewethers_config` section is omitted. A functional Astra/Weave deployment requires explicit ewethers configuration with the appropriate enable flags and intended overlay subnet address and mask. |
| `astra` | `AstraConfig` | *(defaults)* | Astra settings (see [AstraConfig](#astraconfig)). |
| `monitor_run_interval` | `Duration` | `60s` | The interval at which the DPA monitor runs. |
| `svpc` | `SvpcConfig` | *(defaults)* | SVPC MQTT connection settings (see [SvpcConfig](#svpcconfig)). |

### `AstraConfig`

Configure these fields under `[ewethers_config.astra]`. Astra underlay provisioning supports IPv4.
Route prefixes must be less than 32, and the sum of `underlay_ip_rail_id_bit_len` and
`underlay_ip_software_plane_id_bit_len` must be less than 32 to leave host bits.

Route prefixes are written when NICo creates an Astra `DPUDevice` CR or backfills
a CR whose `spec.values` is absent. Existing values are not automatically updated.
Changing these prefixes at the site level requires updating or recreating the
existing `DPUDevice` values and reprovisioning the affected DPUs to apply the new
routes to netplan. Restarting NICo or reprovisioning only the `DPU` CR preserves
the existing `DPUDevice` values and does not apply the new prefixes.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `underlay_rail_route_prefix_len` | `u8` | `16` | Optional override for IPv4 route prefix length (0–31) for each rail in Astra DPUDevice values. |
| `underlay_software_plane_route_prefix_len` | `u8` | `13` | Optional override for IPv4 route prefix length (0–31) for each software plane in Astra DPUDevice values. |
| `underlay_ip_rail_id_bit_len` | `u8` | `3` | Optional override for the number of bits used to identify a rail in the Weave service configuration. |
| `underlay_ip_software_plane_id_bit_len` | `u8` | `2` | Optional override for the number of bits used to identify a software plane in the Weave service configuration. |

Weave adds the software-plane identifier bit length to `ewethers_config.subnet_mask`
to derive the software-plane DHCP route prefix, then adds the rail identifier bit
length for the rail route prefix. With the default `/11` overlay, the default bit
lengths `2` and `3` produce `/13` software-plane and `/16` rail DHCP routes.

Configuration loading rejects route prefix lengths of 32 or greater and a combined
rail/software-plane identifier bit length of 32 or greater for IPv4.

### `SvpcConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `mqtt_endpoint` | `String` | `"mqtt.forge"` | MQTT broker host for the SVPC path. |
| `mqtt_broker_port` | `u16` | `1884` | MQTT broker port. |
| `hb_interval` | `Duration` | `2m` | Heartbeat interval for DPA health checks. |
| `auth` | `MqttAuthConfig` | *(none)* | MQTT authentication settings. |

### `DsxExchangeEventBusConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enable the DSX Exchange Event Bus for managed-host state publishing, BMS metadata subscription, and BMS rack/isolation/heartbeat publishing. |
| `mqtt_endpoint` | `String` | `"mqtt.nico"` | MQTT broker host. |
| `mqtt_broker_port` | `u16` | `1884` | MQTT broker port. |
| `publish_timeout` | `Duration` | `1s` | Timeout for MQTT publish operations. |
| `queue_capacity` | `usize` | `1024` | Event buffer size for DSX publish work (events dropped when full). |
| `auth` | `MqttAuthConfig` | *(none)* | MQTT authentication settings. |
| `topic_prefix` | `String` | `NICO/v1/machine` | Topic prefix used when publishing `ManagedHostState` transitions; the full topic is `{topic_prefix}/{machineId}/state`. NATS subjects are case-sensitive, so this must match the producer pub allow configured on the broker. |
| `periodic_state_republish` | `PeriodicStateRepublishConfig` | *(enabled)* | Periodically re-publish current managed-host state so consumers that miss change events can reconcile (see [PeriodicStateRepublishConfig](#periodicstaterepublishconfig)). |

### `PeriodicStateRepublishConfig`

In addition to publishing on every state change, NICo can re-publish current
`ManagedHostState` on a timer. Republished messages use the same
`{topic_prefix}/{machineId}/state` topic and JSON payload as change-driven
events, so consumers handle them identically.

The same settings also republish each existing machine's last attestation
message to `{topic_prefix}/{machineId}/attestation`. Only `enabled`, `interval`,
and `max_publishes_per_second` apply to it; `scope` and `healthy_republish_every`
do not.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `true` | Enable periodic republishing (on by default whenever the DSX Exchange Event Bus is enabled). Change-driven publishing is unaffected by this setting. |
| `interval` | `Duration` | `5m` | How often a republish sweep runs, clamped to 1 second through 1 hour. |
| `scope` | `RepublishScope` | `all` | Which managed hosts to publish each sweep (see [RepublishScope](#republishscope)). |
| `healthy_republish_every` | `u32` | `1` | When `scope = all`, publish healthy hosts only every Nth sweep; hosts with an active health alert are always published every sweep. `0` is treated as `1`. Ignored when `scope = unhealthy_only`. |
| `max_publishes_per_second` | `u32` | `0` | Upper bound on publishes per second within a sweep, to avoid bursting the broker on large sites. `0` disables pacing. |

### `RepublishScope`

| Value | Description |
|-------|-------------|
| `all` | Republish every managed host each sweep (healthy hosts may be published less often via `healthy_republish_every`). |
| `unhealthy_only` | Republish only managed hosts that currently have a health alert. |

### BF4 Host PF Initialization

Set the root `bf4_host_pf_alignment_enabled = true` to opt in to the behavior in this section. The default is `false`. This setting is read at Core startup, copied into Site Explorer and the machine controller, and supplied to DPF-managed agent charts as `bf4HostPfAlignmentEnabled`. Core-generated template values override that key in `dpu_agent.extra_helm_values`; when disabled, Core omits the key and the chart default is false. Do not override the key through deployment-local DPF service configuration. For directly managed agents, set `bf4-host-pf-alignment-enabled = true` under `[machine]` in their TOML configuration. Agent configuration is read at process startup. BF4 still requires DPF.

With the setting omitted or false, agents skip live PF acquisition, registration does not require accepted PF facts, and the controller follows the existing ACK/health path without PF repair. Site Explorer retains its existing NIC-ID publication and incomplete-intent sweep, without the new API-first BMC adoption, whole-BMC alias deferral or complete-Pair desired-ID refresh. Lifecycle boot selection, Scout selection, HostInband promotion and static-address RPC versioning retain their existing operational policy. Networking-primary attribution remains active so later enablement can distinguish automatic and Operator decisions. The schema migrations, provenance backfill, passive classification retention, additional snapshot fields and read-only presentation changes still apply.

The setting can be enabled after inventory has been created. Install compatible agent images and charts, enable the root setting, and allow the generated agent configuration and pod update to complete before relying on PF admission. Agents must register fresh PF facts and BMC exploration must provide the reports described below. Existing Ready and allocated hosts do not undergo PF-association repair; they receive that correction during their next ingestion or re-ingestion. The setting does not reverse previously persisted PF associations or selections, reinterpret earlier Operator choices, or retroactively reject requests accepted while disabled. Discovery preserves an already protected PF link even when new PF discovery is disabled.

Enabling this setting changes the DPF-managed agent templates for every configured deployment, including BF3 and BF3 GB200. With a compatible chart, the agent configuration, pod checksum, and read-only `/host-sys` mount change, so DPF updates can roll agent pods across those generations. BF2/BF3 agents still skip live PF acquisition.

The remaining paragraphs describe enabled behavior.

The root `dpu_host_pf_pci_controller_id` setting selects host PF 0 independently from each paired BF4 DPU's registered inventory. BF4 support requires recognizable VPD or DMI metadata and `phys_port_name` and `address` attributes from the same DPU netdev. PF collection first requires readable `device/vendor` and `device/device` attributes identifying the NVIDIA BF4 embedded NIC (`15b3:a2df`), excluding CX9s that expose the same semantic PF names. Other PCI identities and missing or unreadable PCI identity attributes are skipped. Missing or unsupported `phys_port_name` attributes and unrelated port names are also skipped. Other PF attribute read failures, invalid MACs, and duplicate controller/PF identities on matching BF4 NICs still fail acquisition. Containerized agents read `/host-sys/class/net/<netdev>/` through a read-only host `/sys` mount at `/host-sys`. DPU OS agents read `/sys/class/net/<netdev>/`. The selected sysfs address must be the host-visible PF MAC for the deployed firmware and DPF configuration. Each BF4 registration retry refreshes these PF facts, including when cached hardware information exists. BF2/BF3 do not collect these PF facts or depend on their availability. Registrations without current or retained BF4 evidence skip BF4 inventory locks and writes. Acquisition and registration share the agent's bounded discovery retry budget. Once accepted as configured or boot-authoritative, a mapping retains its MAC, and a changed protected MAC rejects registration in every host state. Other valid PF observations may change or disappear.

For recognized BF4 DPUs, the configured PF 0 must appear in the current report or previously protected inventory when no host is attached or the host is in `Created`, `ConfigureAstra`, `DpuDiscoveringState`, or `DPUInit`. Missing required facts return `FailedPrecondition` after retaining authenticated BF4 classification and valid observations. Other current host states permit missing first facts so older agents can register and be upgraded. A `Failed` host permits missing first facts only with retained `HostInit`, `Ready`, `Assigned`, or `BootConfiguring` history. Absent history keeps admission strict. `Reset` permits registration during teardown. Initial reingestion requires the PF facts again. These API exceptions do not change upgraded BF4 agents' live acquisition or acquisition-error handling before registration. Topology or machine-group contention during PF inventory admission rolls back that transaction and returns retryable `Unavailable` (API error code 503).

`SetPrimaryInterface` reads the selected DPU's topology for a DPU-attached target, matching the existing `SetPrimaryDpu` path. Selecting an unattached Admin interface through `SetPrimaryInterface` also reads the host's attached DPU topologies to check for a known factory alias. These reads include BF2 and BF3 DPUs, and query or decode failures reject the request before selection changes commit. Hosts without attached DPUs skip the additional read for an unattached interface, as do unattached non-Admin selections.

During unallocated initialization, the controller finalizes BF4 PF links from protected registration mappings at synchronized `WaitingForNetworkConfig`. It preserves static allocations and independent Operator boot intent, reconciles DHCP ownership, and reloads after any repair. After a controller change, an earlier unprotected observation remains insufficient until registration protects that PF mapping. A busy interface or stale snapshot during repair admission causes rollback and immediate requeue. After the other repair admission checks pass, a mismatch between DPU IDs in persisted `DPUInit` state and unchanged attachments causes rollback and ordinary periodic polling. Entry into `HostInit` requires every paired DPU to acknowledge the current network configuration and provide a health report without alerts classified to prevent host state changes. Before publication, nonblocking locks keep declarations and host/DPU exploration reports stable while the PF plan is recomputed. Busy locks or a changed plan cause rollback and immediate requeue. When the host has a BMC MAC but no matching `ExpectedMachine` row, the controller acquires a table-wide SHARE lock on `expected_machines` with `NOWAIT` and retains it through the `HostInit` state compare-and-swap and transaction commit. Acquisition does not wait, but the retained lock can make concurrent inserts, updates, and deletes wait, including writes for unrelated hosts. A missing host exploration row, a missing DPU report or DPU report without systems, unresolved pairing, or missing required PF facts keeps initialization waiting. A stored host report without inventory (including an error-only report) can use configured `fallback_dpu_serial_numbers` for pairing. Hosts already in `HostInit` or `Ready` are outside automatic repair. Any persisted instance, including a deleted instance, also prevents repair. After DPF platform configuration, a recognized BF3 product part retains the factory-MAC path when DMI product data is missing. Missing DMI with an unknown part still waits for classification, and retained BF4 evidence continues to require its PF facts.

Each BF4 PF repair attempt with complete planning evidence acquires blocking exclusive advisory locks on every Admin segment, including unchanged attempts while network acknowledgment or health is pending. Address allocation uses the same segment lock keys, so allocations for other hosts can wait. These locks remain until the repair transaction commits or rolls back. The separate `HostInit` publication transaction checks acknowledgment and health after the repair locks are released. Each later repair attempt acquires those locks again.

Managed-host identification permits a resolved declared integrated NIC when at least one paired DPU is recognized as BF4 from its DPU product part or DPU Redfish system model, or from a serial-matched host inventory part number selected as BF4 by the effective pairing rules and matching a built-in BF4 part-number prefix. An OEM-only pairing rule does not by itself enable this exception. BF2/BF3-only hosts retain their previous identification behavior. A resolved declared primary takes precedence over automatic UEFI, chassis, and serial ordering for desired boot selection. At the checkpoint, an unresolved declaration also supplies its exact boot MAC independently of networking. On hosts with managed BF4 DPUs, declaring an integrated NIC does not promote it for networking, including when it leases before ingestion or after PF finalization. An existing Operator networking-primary choice remains protected, including when it selects that integrated NIC. Boot intent is stored independently. Other DPU generations retain declared-NIC promotion. Delayed promotion of a secondary prediction preserves an interface's existing primary status across generations when the interface already belongs to the prediction's machine and has the same MAC. For a host with a current primary DPU, a retained `Ready`, `Assigned`, or `BootConfiguring` history entry or an explicit choice of primary DPU preserves that DPU for networking while a resolved declared NIC can supply desired boot intent, including when the NIC already has an owned interface. Validation completion alone does not qualify as previous operation, because failed and skipped runs also record completion. An existing Operator boot selection takes precedence over the declaration, including during initial boot. A declared integrated NIC can supply desired boot intent before its first DHCP lease, but every managed BF4 DPU still needs its required PF facts. Redfish interface IDs remain optional, are enriched only for the same MAC, and follow `retained_boot_interface_window` when restored during repair. During pending BF4 initialization, no-MAC `MachineSetup` and `SetDpuFirstBootOrder` requests that resolve to a managed host require an existing Operator or ExpectedMachine desired target. Otherwise, they return `FailedPrecondition`. Explicit-MAC requests to a managed host retain Operator authority. Before BMC association, a no-MAC request by BMC IP can resolve to an unowned interface and use the provisional explored boot candidate for a direct Redfish operation. The direct operation does not persist Operator boot intent.

If any eligible Admin segment uses `Reserved`, first host-link bootstrap requires an existing `machine_interfaces` row for the DPU factory MAC in an eligible Admin segment. Preallocate that interface before initial registration or Explorer creation, even when the configured PF uses a different MAC, because bootstrap precedes PF finalization. A different corrected PF selected as the active networking primary on `Reserved` Admin needs preallocated addresses for every family served by its segment unless a same-segment `Dhcp` allocation can transfer from another link. Factory-MAC `Static` addresses stay with that MAC. Dormant corrected links do not each require active addresses.

For API-first inventory across DPU generations, associating a missing BMC requires a successful exploration whose report is accepted in that iteration. Existing associations remain authoritative. If `explorations_per_run = 0`, explicitly request a successful Site Explorer exploration to complete a missing association.

The BF4 checkpoint reads host and DPU exploration reports at the BMC addresses selected in the managed-host snapshot (IPv4 when both address families are present).

A successful probe at another address can associate the BMC without satisfying that report requirement. With `explorations_per_run = 0`, explicitly request successful Site Explorer exploration at each BMC address selected in that snapshot.

Initial boot and its failure recovery use the stored desired boot target, independently of the networking primary. When no desired selection is stored, boot resolution falls back to the owned primary interface, otherwise the lowest-MAC non-underlay owned interface, then a usable prediction. The BF4 checkpoint publishes its settled automatic choice before `HostInit`, preserves Operator and ExpectedMachine boot MACs against automatic replacement, and enriches only same-MAC interface IDs without changing the selection source or decision time. The checkpoint also refreshes a protected complete pair when the current host report supplies a different usable Redfish ID for the stored desired MAC. An independently selected owned data NIC receives the same refresh. This opens one desired generation pending verification while preserving the MAC, selection source, and decision time. MAC-only enrichment preserves verification when the selected MAC and boot source remain unchanged and its current desired generation was already verified. A current declaration may update ExpectedMachine boot intent; existing Operator boot intent retains precedence over declarations. Site Explorer also refreshes an existing desired pair when a host report resolves the selected MAC to a different nonempty Redfish ID. This opens a new desired generation pending verification while preserving the MAC, selection source, and decision time. This refresh applies across host generations and does not depend on `scout_boot_interface_correction_enabled`. A pending desired version blocks new allocation. Eligible unassigned `Ready` hosts subsequently enter `BootConfiguring`, which can restart the host, including Supermicro's unlock/restart path. An already committed instance takes precedence over disruptive reconciliation. Missing selected MACs or usable IDs retain the last-known pair. For these refreshes, updates to a host's owned and predicted Redfish interface IDs commit in the same transaction as any desired boot interface ID update. Contention rolls back that host's attempted update, and eligible retained reports are retried without requiring a fresh successful probe. This atomicity covers those stored IDs for one host. Redfish operations already issued can still complete using the earlier ID. When preserving a working or Operator-selected DPU for networking, the checkpoint reuses stored automatic boot provenance only when the stored boot MAC matches that DPU's prior primary PF or corrected PF. Otherwise, the replacement uses the ordering source for the corrected MAC or `LegacyUnknown`. A later primary-selection command updates the desired boot selection through its existing versioned transaction; declarations and leftover predictions cannot override that stored choice.

Across host generations, initial host creation publishes reported Redfish interface IDs after provisional inventory writes and before the creation transaction commits. Publication uses nonblocking (`NOWAIT`) row locks. Lock contention during publication rolls back the creation attempt. A later Site Explorer iteration can retry the host after contention clears.

During existing-host report reconciliation, reports for different addresses of the same BMC interface must agree on the usable canonical Redfish ID for each shared MAC. A conflicting ID for any shared MAC defers that BMC's ID publication, report-driven zero-DPU inventory work, and incomplete desired-boot-interface reconciliation. Existing IDs, desired intent, selection metadata, and verification remain unchanged by those deferred writes. Other BMCs continue normally. Missing or blank IDs and disjoint NIC inventories do not establish a conflict. Recovery requires updated reports that agree, or removal of the conflicting address from eligible inventory. Routine or explicitly requested Site Explorer exploration can supply agreeing reports and retry inventory work. No additional probes are forced, so `explorations_per_run = 0` requires explicit exploration. Initial machine creation precedes this guard and retains its existing behavior.

Across generations, qualifying [`AssignStaticAddress` and `RemoveStaticAddress`](https://github.com/dsx-ai-factory/infra-controller/blob/c20d0d43012a443e7fab59e06b37b2b46ecfdf05/crates/rpc/proto/forge.proto#L325-L338) changes to active primary Admin addresses commit the address and the machine group's `network_config_version` together. If the machine group check finds contention, the operation returns `Unavailable` and rolls back the address change. Retry the complete request after contention clears.

Explorer recognizes BF4 from DPU product parts, DPU Redfish system models, or serial-matched host inventory part numbers selected as BF4 by the effective pairing rules and matching a built-in BF4 part-number prefix. Explorer preserves host inventory BF4 evidence in provisional hardware data only when creating a new DPU machine, without supplying authenticated PF inventory. Re-exploration does not backfill that evidence into existing DPU hardware data. Automatic target withholding starts after BF4 classification becomes available. Discovery refresh preserves known BF4 classification separately even when a new report omits identifying metadata, without accepting provisional PF observations. Withholding also covers `Failed` before retained `HostInit`, `Ready`, `Assigned`, or `BootConfiguring` history; later failure recovery retains ordinary behavior. The checkpoint rechecks automatic intent written before classification.

For the `c2pf0` BF4 deployment described in [the host PF selection issue](https://github.com/dsx-ai-factory/infra-controller/issues/4503), set the root `dpu_host_pf_pci_controller_id = 2`. With DPF enabled, also set `dpf.deployment_scoped_service_interfaces = true` and ensure any explicit BF4 intercept topology selects controller `2`, PF `0`. Leaving the default `1` can select `c1pf0` when both mappings are reported.

Enabling deployment scoping retains the existing cleanup behavior: NICo deletes every `DPUServiceInterface` without a node selector throughout the DPF namespace, including BF3 and BF3 GB200 resources regardless of ownership. NICo creates only the replacements generated from configured deployment profiles. Intercept topology is also shared across deployment profiles. Follow the [initial migration procedure](#migrating-existing-dpf-deployments-to-intercept-topology) when enabling that topology or the [topology-change procedure](#reversing-or-changing-intercept-topology) when changing it. Both procedures require cleanup and DPU re-ingestion for every affected profile.

Deploy upgraded BF4 DPU agents before upgrading Core for BF4 initialization. For real containerized agents, roll out a compatible `nico-dpu-agent` chart before or together with the agent image. The chart must mount the DPU's `/sys` read-only at `/host-sys` in the agent container. Without the mount, PF acquisition fails before registration, including on hosts already in `Ready`.

Controller changes require coordinated configuration and DPF maintenance. Disabling `bf4_host_pf_alignment_enabled` with a nondefault controller configured also restores controller `1` in generated scoped BF4 PF/VF `DPUServiceInterface` selectors and requires the same maintenance. These changes do not migrate running hosts' database PF associations or stored boot and networking selections automatically. DPF startup still applies changed scoped PF/VF `DPUServiceInterface` controller selectors to existing Kubernetes resources. Before enabling alignment, ensure existing BF4 intercept topologies select PF 0 on the configured controller. With alignment enabled, a topology using a nonzero PF, such as `c2pf3`, fails Core startup under every controller setting because a controller override cannot change PF selection. Stop or drain old API replicas before enabling BF4 initialization and restart agents whose only successful registration reached an old API. A separate database column preserves accepted PF facts against old discovery JSON writers. It cannot make an old controller enforce the new initialization checkpoint.

Machine-a-tron's BF4 discovery reports supply only `c1pf0`. BF4 simulation therefore supports only `dpu_host_pf_pci_controller_id = 1`.

During a mixed-version forward rollout, prevent DPU registration for hosts with corrected BF4 PF links from reaching predecessor APIs, including hosts already in `HostInit`, `Ready`, or allocated to an instance. An agent restart or DPU reboot triggers registration. Keep an upgraded registration path available or prevent these registration attempts while predecessor APIs run. A predecessor can reattach the retained factory-MAC interface to its DPU, creating a second host link for that DPU. Upgraded registration then returns `FailedPrecondition`, and managed-host snapshots can contain duplicate DPU entries. If this occurs, stop affected registrations to predecessor APIs and restore an upgraded API path. Recovery requires a reviewed repair of the stale interface-to-DPU associations before retrying affected registration. No nondestructive public recovery command is provided: upgrading or reasserting primary does not remove the duplicate association, and automatic PF repair does not apply to `Ready` or allocated hosts.

### `DpfConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `true` | Enable DPF Kubernetes deployment. Set `false` to disable it explicitly. |
| `multiClusterSupport` | `bool` | `false` | Use DPUService-based Service names and peer addresses in NICo's DHCP, FMDS, dpu-agent, and OTel charts. NICo passes this value as top-level `multiClusterSupport` to all four charts and sets HBN and DTS `service.nameSource` to `dpuService` when enabled or `release` otherwise. These values take precedence over per-service Helm overrides. Omission or `false` preserves legacy Service names and addresses. Enable only with DPF 30.0 rc.4 or newer, compatible NICo charts, and HBN and DTS charts supporting `service.nameSource`. Older HBN/DTS charts ignore this value and retain release-based names, so leave this flag disabled with those versions. Read at startup; changing it requires restarting NICo and coordinating the service rollout. HBN/DTS Service renames recreate the Services and can conflict with fixed NodePorts during upgrades. This setting does not configure additional DPU clusters. |
| `enable_pci_switch_emulation` | `bool` | `false` | Add `PCI_SWITCH_EMULATION_ENABLE=1` to provisioning nvconfig for every deployment, including BF3 GB200 and the Astra flavor template, to enable PCI switch emulation for DPU-emulated storage. Read at NICo API startup. Changing this setting changes flavor hashes and makes existing BF3 and generic BF4 DPUs eligible for reprovisioning through the normal update flow. Astra template changes apply on provisioning; NICo does not detect template-only drift, so existing Astra DPUs need explicit reprovisioning. Omitted or `false` leaves the parameter unset; it does not explicitly disable firmware emulation. |
| `deployment_scoped_service_interfaces` | `bool` | `false` | Migration knob for deployment-scoped DPUServiceInterfaces. BF3 sites (including BF3 GB200) and BF4-generic-only sites use unscoped interfaces by default for backward compatibility. BF4 Astra requires this setting so the whole DPF namespace uses scoped ServiceInterfaces and legacy unscoped ServiceInterfaces cannot also bind Astra nodes. When enabled, NICo removes legacy unscoped ServiceInterfaces before creating scoped replacements. If cleanup remains incomplete for ten minutes, NICo logs an error and continues waiting. If an operator manually completes unscoped cleanup, NICo creates scoped replacements. The setting is read only at startup. To return to unscoped interfaces, stop NICo, delete the scoped ServiceInterfaces and wait for their deletion, then restart NICo with this set to `false`. If scoped ServiceInterfaces exist, DPF initialization rejects a `false` value. |
| `pf_total_sf_reserved` | `u32` | `30` | SF capacity reserved beyond the NICo-managed HBN, DHCP, and FMDS endpoints and service-VPC reservations when an intercept-bridging inventory is configured. NICo sets `PF_TOTAL_SF` to the effective inventory's endpoint count plus independent SF reservations and this value for BF3 and generic BF4. Without configured intercept bridging, this value is the complete `PF_TOTAL_SF` for BF3 and generic BF4, preserving the legacy default of `30`. BF4 Astra ignores this setting: its base commitment is `17 + 2V` with intercept topology, where `V` is the number of VF entries selected by the configured intercept-bridging inventory, or `40` without intercept topology. Astra adds `2*S + A_max + X` for configured service slots, endpoint reservations, and independent headroom, plus any additional direct SF demand. Changing this value changes the BF3/generic-BF4 flavor. Changing Astra's intercept inventory changes its `DPUFlavorTemplate`; initial topology enablement automatically removes the pre-topology scoped PF/VF ServiceInterfaces described above, while reverse and subsequent topology changes require controlled manual cleanup. Every intercept-inventory change requires DPU re-ingestion, even when the serialized flavor and its hash remain unchanged. Operators must select a value compatible with their platform's SF and BAR capacity. With positive service slots, the BF3/generic-BF4 generated pool must also fit the deployment's `max_sf_per_pf`. GB200 always emits a fixed 128-SF profile, and commitment must always fit 128. Without intercept bridging, commitment must also fit `pf_total_sf_reserved`. With intercept bridging, commitment plus this extra reserve must fit 128 when any of `service_vpc_slot_count`, `max_active_service_vpc_interfaces_per_dpu`, or `additional_managed_sf` is positive. When all three are zero, the shared reserve is excluded from the 128-SF check to preserve existing overrides. With configured intercept bridging, startup rejects commitment plus reserve above `u32::MAX` even when all three are zero. |
| `dhcp_on_all_static_vfs` | `bool` | `false` | Claims every static VF (VF0–VF15) with HBN and DHCP for topology-free BF3, BF3 GB200 and generic BF4, instead of the legacy VF0–VF13 HBN inventory with its VF0–VF7 DHCP subset, so tenants on VF8–VF15 get a network and an address by DHCP. VF14 and VF15 get an HBN endpoint (`pf0vfN_if`) and a DHCP endpoint (`d_pf0vfN_if`), the names intercept bridging uses. VFs at or above `dpu_config.num_of_vfs` are still omitted, and VF15 is the highest VF claimed, matching the intercept-bridging bound. `false` keeps existing ServiceInterfaces and SF use unchanged. When `true`, each retained VF8–VF13 adds one DHCP ServiceInterface and one SF, and VF14 and VF15 each add one HBN interface, two ServiceInterfaces and two SFs: NICo counts 37 endpoints for BF3 or 38 for generic BF4 with the default 16-VF inventory and rejects a smaller `pf_total_sf_reserved` at startup. With no service-VPC slots or additional managed SFs, use `48`: DPF and DPU services use SFs that NICo does not count, and a BF3 DPU used two more SFs than NICo counted. If the site also reserves SFs (`service_vpc_slot_count`, `max_active_service_vpc_interfaces_per_dpu`, `additional_managed_sf`), add those reservations and headroom on top. On generic BF4 each SF uses `PF_SF_BAR_SIZE=14` (16 MiB), so confirm the platform supports the resulting BAR size. VF14 and VF15 also add two HBN interfaces, so two fewer service-VPC slots fit HBN's 32-interface limit. The topology-free DHCP ACL already covers `pf0vf0_if`–`pf0vf15_if`, so the flavor changes only through `PF_TOTAL_SF`. Changing it on a site with ingested DPUs is an inventory transition that also changes the DHCP service configuration, so follow the same order as other inventory transitions: set `dpf.dpu_service_sync_enabled=false`, prevent new allocations on affected hosts, and drain their tenant workloads, because re-ingestion and the reprovisioning triggered by a changed DPUFlavor interrupt every VF on the DPU and a managed-host reset refuses a host with a live instance unless the operator accepts destroying it; then stop NICo, change the value (and `pf_total_sf_reserved` if needed), restart, re-ingest each affected DPU and verify its ServiceInterfaces and DHCP service, then restore `dpf.dpu_service_sync_enabled=true`, restart, and resume allocations. On BF3 GB200 the DPUFlavor hash does not change, because that profile always emits `PF_TOTAL_SF=128`, so NICo does not mark existing DPUs for reprovisioning; re-ingest them explicitly. Disabling it follows the same order and removes the HBN and DHCP endpoints of VF14 and VF15; NICo does not prune ServiceInterfaces, so after stopping NICo delete the `pf0vf14` and `pf0vf15` ServiceInterfaces (with `deployment_scoped_service_interfaces = true`, delete the per-deployment names instead: `pf0vf14-<suffix>` and `pf0vf15-<suffix>`, where the suffix is `bf3`, `bf3gb200` or `bf4`) before restarting and re-ingesting. Ignored with intercept bridging, which already chains DHCP on every selected VF, and for BF4 Astra. |
| `dpu_service_sync_enabled` | `bool` | `true` | Whether NICo automatically releases DPF maintenance holds for changed DPUDeployment-owned DPUService revisions whose `upgradePolicy.applyNodeEffect` is `true`, after confirming that the host's DPUs match their DPUDeployment. The setting selects who opens an existing gate; it does not add one. NICo services, HBN, DTS, and extra services use the gated default. The setting does not govern direct, detached DPUService objects, including `nico-service-vpc`. Setting it to `false` leaves service-update holds for deliberate operator release. Provisioning still releases its own NodeEffect holds regardless of this setting and clears pending service-sync markers. |
| `dpu_agent_bootstrap_ca` | `DpfDpuAgentBootstrapCa` | `legacy_download` | Bootstrap trust for the containerized DPU agent. Supports `legacy_download` and `mounted`, as described in the following examples. |
| `services` | `Box<DpfMandatoryServicesConfig>` | built-in mandatory-service defaults | Helm chart, image, pull-secret, and `extra_helm_values` settings for the six mandatory DPF services. |
| `extra_services` | `Box<DpfExtraServicesConfig>` | built-in extra-service defaults | Site-wide Helm chart, image, pull-secret, and `extra_helm_values` settings for deployment-specific services. BF4 Astra uses Weave DHCP agent, Weave flow controller, and Xplane; BF3 and generic BF4 do not render them. |
| `docker_image_pull_secret` | `Option<String>` | — | Override for the Kubernetes `imagePullSecrets` entry used to pull mandatory-service images (applied to every mandatory service except `dts` and `doca_hbn`, which take a pull secret only from their per-service config). It is the fallback for an Astra extra service that has no per-service pull secret. |
| `proxy` | `Option<DpfProxyDetails>` | — | Proxy configuration for the DPU. When set, containerd on the DPU routes outbound HTTPS traffic through it. |
| `registry_mirrors` | `Vec<DpfRegistryMirror>` | `[]` | Containerd registry mirrors for the DPU, one `[[dpf.registry_mirrors]]` table per upstream registry. Each entry adds `/etc/containerd/certs.d/<upstream>/hosts.toml` to each deployment's DPUFlavor or BF4 Astra DPUFlavorTemplate, so the DPU pulls that registry's images from `mirror` first and falls back to the upstream registry. containerd on the DPU reads the files only when its registry `config_path` includes `/etc/containerd/certs.d` (the default from containerd 2.2). Fields: `upstream` (registry host as it appears in image references, `host[:port]`), `mirror` (`http://` or `https://` URL without userinfo, query, or fragment), `override_path` (default `false`), `server` (optional fallback registry URL), `ca_pem` (optional PEM certificate bundle for the mirror; at least one certificate is required, and every certificate must parse), and `dial_timeout` (optional, longest wait for a connection to the mirror before containerd falls back, a whole number of seconds or milliseconds such as `5s` or `500ms`; containerd's default is 30 seconds, and the key takes effect from containerd 2.1). Invalid entries and a repeated `upstream` are rejected at startup, before NICo writes any DPF resource. Adding, changing, or removing an entry creates a new flavor and reprovisions BF3 and generic BF4 DPUs. For BF4 Astra, the changed template reaches existing DPUs on their next reprovision. |
| `extra_bfcfg_parameters` | `Vec<String>` | `[]` | `bf.cfg` lines appended to each deployment's [DPUFlavor `bfcfgParameters`](https://github.com/NVIDIA/doca-platform/blob/15f1775b1baa453fa8d7f53082ece17f8f2bf091/docs/public/developer-guides/api/dpuflavor.md) — for example, a DPU login password (`ubuntu_PASSWORD='$6$...'`). These site-wide lines are appended first, followed by that deployment's own `extra_bfcfg_parameters`. Entries are passed through verbatim; NICo applies no quoting or interpretation. Entries containing `{{` are rejected at startup. Changing this list creates a new DPUFlavor resource and reprovisions the affected deployment's DPUs; the new parameters take effect during DPU re-install. |
| `deployments` | `DpfDeploymentsConfig` | *(default)* | Per-generation DPUDeployment configurations. BF3 is always present with defaults; BF4 variants are opt-in. A deployment can override individual fields of its supported extra services. |

DPF version requirements are embedded from
[`helm-prereqs/dpf-versions.toml`](../../../../helm-prereqs/dpf-versions.toml)
at build time and cannot be overridden in site configuration. With DPF enabled,
startup reads `DPFOperatorConfig.status.version` once and rejects versions below
`version` before SDK initialization writes Kubernetes resources. Newer versions
are accepted. Comparison uses semantic version precedence, ignores build
metadata, and treats prereleases as older than their corresponding final
release. A missing, unreadable, invalid, or timed-out installed version fails
startup. Disabled DPF skips the lookup. Changing the manifest requires
rebuilding and restarting NICo. It does not upgrade DPF.

### `DpfDeploymentConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `bfb_url` | `Option<String>` | BF3 bf-bundle URL when the complete deployment block is omitted | BlueField firmware bundle used for BF3 provisioning. A written BF3 deployment block must set a site-qualified value. Mutually exclusive with `bluefield_software`. BF4 requires `bluefield_software` instead. |
| `bluefield_software` | `Option<BlueFieldSoftwareConfig>` | — | BF4 OS ISO and PSID-to-PLDM firmware source. BF4 requires this field with at least one `pldm_fw_bundle` entry. |
| `flavor_name` | `String` | `carbide-dpu-flavor` | Base name for the generated BF3/generic-BF4 `DPUFlavor` or Astra `DPUFlavorTemplate`. |
| `deployment_name` | `String` | `nico-deployment-v2` | Name of the generated `DPUDeployment`. |
| `node_label_key` | `String` | `carbide.nvidia.com/controlled.node.v2` | Label key used to select DPU nodes for this deployment. |
| `max_sf_per_pf` | `u32` | `126` | Operator-declared SF ceiling per parent PF for BF3 and both BF4 profiles when service slots are enabled. Must then be positive. Omission in a written deployment block also uses 126. Rejects a generated `PF_TOTAL_SF` above this ceiling before initialization writes. The platform's per-SF BAR size determines the corresponding allocation. Ignored with zero slots on BF3/generic BF4 to preserve existing pool overrides. Astra also applies it to positive independent headroom and additional direct SF demand, and ignores it only when slots, headroom, and additional direct SF demand are zero. It bounds the pool rather than adding capacity or changing the flavor by itself. Operators must qualify the effective ceiling for the deployment's platform/firmware tuple, including an omitted value's accepted default of 126. For Astra, SF/BAR qualification must precede deploying positive slots, endpoint reservations, independent headroom, or additional direct SF demand, even with an empty family list. NICo does not verify hardware qualification. BF3 GB200 uses its fixed 128-SF profile and ignores this generic ceiling. Astra derives its SF commitment from its effective inventory plus fixed Weave allocations and validates the full total against this ceiling without consuming `pf_total_sf_reserved`. Its BAR envelope is this ceiling multiplied by 16 MiB per parent PF. |
| `service_vpc_enabled_address_families` | `ServiceVpcEnabledAddressFamilies` | `[]` | Declares that this deployment's service-VPC CNI runtime and family-specific raw NAD are installed and verified for canary admission. Qualify the complete attachment path on authorized canaries before admitting other workloads. Accepted values are `ipv4` and `ipv6`. Order is irrelevant. Duplicates and unknown values fail startup configuration parsing. The BF3 declaration also applies to the derived BF3 GB200 deployment, while generic BF4 has an independent declaration. Enabling a family on any supported concrete deployment enables creation of global dormant registration parents for that family. Omission and an empty list retain the configured deployment (and for BF3, its GB200 derivative) in the per-target capability map with no enabled families. A new registration is deferred when no supported deployment enables its family. Both IPv4 and IPv6 registrations resume with their persisted IDs and MACs after enablement. The setting does not create, inspect, or delete the shared network runtime. Before IPv4 canary admission is enabled, operators must explicitly enable the stable `nico-service-vpc` platform release, verify DPF's CNI installer supplied compatible OVS and DHCP binaries, and verify the NAD and DHCP CNI DaemonSet converged. Before IPv6 canary admission, install and verify the host `nico-service-vpc-ipam` executable and shared protected AgentLocal socket on every eligible DPU and enable the separate `nico-service-vpc-ipv6` NAD in the same platform release. Follow [IPv6 rollout qualification](../../../../bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) before admitting other workloads. Astra has an independent family declaration and requires deployment-scoped ServiceInterfaces. Reference-bearing registrations remain repairable after a family is disabled. Registrations whose DPUService remains observable also retain and repair their parent graphs without an instance reference. |
| `services` | `Option<Box<DpfMandatoryServicesConfig>>` | inherit `[dpf.services]` | Optional complete per-deployment mandatory-service override. Omitted service entries use built-in defaults rather than top-level values. |
| `extra_services` | `BTreeMap<DpfExtraService, DpfServiceConfigOverride>` | `{}` | Deployment-local overlays for supported extra services. |
| `enable_delay_host_init` | `bool` | `false` | When enabled, delay host initialization until the DPU's `DPUServiceCriticalPodsReady` condition is true. |

Every active DPF deployment must use distinct `deployment_name`, `flavor_name`, and `node_label_key` values. A deployment `node_label_key` must not be `feature.node.kubernetes.io/dpu-enabled`, which marks every DPF-managed node, or `carbide.nvidia.com/host-bmc-ip`, whose per-node contextual value is the host BMC address. These checks use the local configuration and do not query or modify cluster resources.

BF4 generic/Astra selection uses the current Expected Machine interface declaration. Changing an existing DPF-ingested BF4 host between generic BF4 and Astra is [unsupported until a complete transition is qualified](../../../../docs/provisioning/expected-machine-interfaces.md#change-bf4-deployment-class). Preserve exact, case-sensitive `nic_type == "CX9"` presence, including with empty service-VPC family lists. Managed-host reset and ordinary DPU reprovisioning are insufficient.

Install and verify the family runtime and NAD before admitting an authorized canary. Qualify its complete traffic path before admitting other workloads. A written deployment block must include its required identity fields and provisioning source:

```toml
[dpf.deployments.bf3]
flavor_name = "carbide-dpu-flavor"
deployment_name = "nico-deployment-v2"
node_label_key = "carbide.nvidia.com/controlled.node.v2"
# Use the BF3 BFB qualified for this site's platform and firmware.
bfb_url = "https://artifacts.example.com/bluefield/site-qualified-bf3.bfb"
service_vpc_enabled_address_families = ["ipv4"]
```

At least one fixed service-VPC slot must be configured before a supported deployment enables a family. The configuration is read once at API startup, so all Core replicas must receive the same configuration. During a rollout that changes enabled families or slot inventory, quiesce extension-service registration creates and updates. Wait for in-flight updates and registrations for already-enabled families to settle, but do not wait for declarations held in `Creating` solely because their family is disabled. The enabling restart resumes them. Changes to `service_vpc_slot_count` are eventually consistent after every Core replica runs the new inventory. During a rolling restart, periodic `Ready` reconciliation continues, so replicas using old and new inventories can temporarily create and remove conflicting parent graphs. Prefer a non-overlapping restart to avoid this churn. If using a rolling restart, keep registration writes quiesced until every replica is running the same configuration and reconciliation has converged. Registration parents are common dormant DPF resources. A new attachment requires every target DPU's deployment to enable its registered family (`ipv4` or `ipv6`), along with the other admission prerequisites. Admission resolves each target deployment from persisted DPU product data and the current Expected Machine interface declaration. It rejects unresolved or family-disabled targets using configured deployment family sets without a synchronous Kubernetes query ([issue #6125](https://github.com/dsx-ai-factory/infra-controller/issues/6125)). Family admission is an operator declaration of runtime and NAD readiness. Restrict attachment writers to authorized canaries until complete traffic-path qualification is recorded. Core does not probe a live NAD, host executable, socket, or pod during admission.

Each entry under `[dpf.services]` accepts a chart-native `extra_helm_values` table. NICo deep-merges it over generated `DPUServiceTemplate` values. Nested scalars and arrays replace generated values. DPF applies NICo's deployment-specific `DPUServiceConfiguration` values after the template values. Top-level and per-deployment service fields both overlay the service's built-in defaults.

The platform-release behavior below applies only when `dpf.enabled=true`. When `dpf.enabled=false`, Core ignores the platform-management value after configuration parsing and performs no platform-release validation or stable DPUService query or write.

An explicit top-level `nico-dhcp-server` IPv4 or IPv6 control manages a stable, family-neutral detached DPUService and Helm release named `nico-service-vpc`. Core keeps that release separate from DPUDeployment service revisions and disables its NICo DHCP server DaemonSet and Service. When enabled, the chart renders the selected family NADs. IPv4 starts a privileged node-local DHCP CNI daemon using DPF's installed binary. IPv6 uses the static IPAM executable installed by the agent. For example, enable IPv4 through:

```toml
[dpf.services.dhcp_server.extra_helm_values.serviceVpcNetworks.ipv4]
enabled = true
```

Chart defaults apply first. Core uses the top-level DHCP service's repository URL, image settings, pull secret, and `extra_helm_values` for the stable release, but pins its chart name and version to the `nico-dhcp-server` package built with the running Core release before forcing only `serviceDaemonSet.enabled = false`. Sibling DaemonSet settings remain available to configure the DHCP CNI daemon. This suppresses only the NICo DHCP server and Service; the IPv4 network switch independently renders the NAD and DHCP CNI daemon. This allows deployment-owned DHCP releases to remain on a predecessor chart without causing the stable release to deploy another DHCP server. Deployment-owned DHCP releases preserve an omitted IPv4 switch and replace an explicitly supplied `serviceVpcNetworks.ipv4.enabled` leaf with `false`, including both BF3 and its derived BF3 GB200 configuration. Core removes the complete `serviceVpcNetworks.ipv6` block from deployment-owned releases because predecessor chart schemas reject it. The stable platform release retains the family values. DPF deployment-specific `DPUServiceConfiguration` values apply after template values but do not enable this chart field. A deployment-local mandatory `services` block replaces the top-level mandatory-service set only for that deployment and does not change the stable release.

With either explicit Boolean value, Core reconciles only the stable DPUService at startup and refuses to adopt a same-name object without its expected platform label and immutable identity. Explicit management requires a nonempty Helm chart version from the Core build. Omitting both family controls preserves deployment-only configurations by performing no platform DPUService query or write. While either control is explicit, an omitted family uses its chart default (`false`); retain existing family controls when enabling another family. Omitting both family controls leaves any existing stable object unchanged and must not be used to disable an enabled network. Core synchronously validates the platform-management object structure, the Boolean `enabled` value, and the packaged chart version. Errors from those checks fail startup, as do DPUService ownership, identity, and Kubernetes API reconciliation errors. Helm validates other chart-native values, including unknown family fields and the fixed NAD name and MTU, during asynchronous DPF and Argo CD reconciliation. Schema or template failures do not fail Core startup. If later DPUService reconciliation fails, DPF initialization can already have written the shared BMC Secret and deployment resources, and Core does not roll those writes back. A successful DPUService create or patch returns before the Argo Applications, NAD, DHCP CNI DaemonSet, and daemon socket converge. Core readiness and Helm `--wait` can succeed before that convergence. DPF and Argo CD cannot prevent a separately configured, differently named application from rendering the same fixed NAD or owning the same daemon socket, so operators must exclude such releases and verify every Argo Application generated for the stable release converges. Changing one top-level family value to `false` updates the same release so Argo can prune that NAD (and the DHCP CNI daemon for IPv4) after its consumers have drained. Keep the other family's settings unchanged. The [NICo DHCP chart documentation](../../../../bluefield/charts/nico-dhcp-server/README.md#ipv4-service-vpc-network) defines the IPv4 contract; its [IPv6 section](../../../../bluefield/charts/nico-dhcp-server/README.md#ipv6-service-vpc-network) defines static IPAM installation, qualification, enablement, and rollback.

The topology-derived `[dpf.services.doca_hbn.extra_helm_values.resources]` value `nvidia.com/bf_sf` is reserved: NICo restores the effective HBN interface count after applying operator overrides so the SF request, interface assignment, and startup configuration cannot diverge.

```toml
[dpf.services.dpu_agent.extra_helm_values.fmds]
sign_proxy_url = "http://dsx-imds.dpf-operator-system.svc.cluster.local:8080"
```

Omitting `[dpf.dpu_agent_bootstrap_ca]` preserves the historical download URL.
Use the following configuration to retain download mode while overriding the
complete endpoint URL:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "legacy_download"
# Optional full endpoint URL. Omit to use the agent default.
url = "http://carbide-pxe.forge/api/v0/tls/root_ca"
```

Use the following configuration to project an existing Secret into the DPU
agent init container:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "mounted"
object_kind = "secret"
name = "nico-bootstrap-ca-v1"
key = "ca.crt"
```

Use the following configuration for a ConfigMap that already exists in every
target DPU cluster:

```toml
[dpf.dpu_agent_bootstrap_ca]
source = "mounted"
object_kind = "config_map"
name = "nico-bootstrap-ca-v1"
key = "ca.crt"
```

The URL override changes routing, not the initial trust model. An HTTPS URL is
authenticated only when its server certificate chains to a root already
trusted by the shared dpu-agent image.

Mounted mode never falls back to the legacy download. The shared published
dpu-agent image does not embed a site-specific trust anchor. A mounted
ConfigMap must already exist in the DPU cluster. A suitably labeled Secret can
be propagated there by DPF.

### `RmsConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `api_url` | `Option<String>` | — | RMS API URL for rack-level firmware upgrades and power sequencing. |
| `root_ca_path` | `Option<String>` | — | Path to the root CA certificate for TLS verification. |
| `client_cert` | `Option<String>` | — | Path to the client certificate PEM for mTLS. |
| `client_key` | `Option<String>` | — | Path to the client private key PEM for mTLS. |
| `enforce_tls` | `bool` | `true` | Enforce TLS when connecting to RMS. |
| `scale_up_fabric_manager_api_version` | `ScaleUpFabricManagerApiVersion` | `v2` | **Deprecated.** Accepted and ignored. Accepts `v1` or `v2`; any other value fails config load. ScaleUpFabricManager configuration submits an asynchronous job and polls it to completion. |

### `SpdmConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `false` | Enable SPDM hardware attestation. |
| `nras_config` | `Option<nras::Config>` | — | NRAS configuration for secure boot verification. |

### `MachineIdentityConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Master switch for machine identity APIs (opt-in; set `true` with `current_encryption_key_id` and credentials). |
| `algorithm` | `String` | `"ES256"` | Signing algorithm for per-org keys. |
| `token_ttl_min_sec` | `u32` | `60` | Minimum token TTL in seconds. |
| `token_ttl_max_sec` | `u32` | `86400` | Maximum token TTL in seconds. |
| `token_endpoint_http_proxy` | `Option<String>` | — | HTTP proxy for token endpoint calls (SSRF mitigation). |
| `current_encryption_key_id` | `Option<String>` | — | Key-id for encrypting new tenant identity ciphertext (selects from the `machine_identity.encryption_keys` secrets). |
| `trust_domain_allowlist` | `Vec<String>` | `[]` | Trust domains allowed for tenant JWT `iss` (normalized host). Empty allows any. Patterns: exact hostname, `*.suffix` (one label under suffix), `**.suffix` (suffix or any subdomain). |
| `token_endpoint_domain_allowlist` | `Vec<String>` | `[]` | Allowed DNS names for the `token_endpoint` URL host (`http://` / `https://` only). Empty allows any; same pattern syntax as `trust_domain_allowlist`. |
| `signing_key_overlap_max_sec` | `u32` | `604800` | Upper bound for `signing_key_overlap_sec` on `SetTenantIdentityConfiguration` when `rotate_key` is true (seconds). |

### `MeasuredBootMetricsCollectorConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `enabled` | `bool` | `false` | Enable measured boot metrics export. |
| `run_interval` | `Duration` | `60s` | Polling interval for boot measurement data. |

### `MachineValidationConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enable machine validation tests. |
| `test_selection_mode` | `MachineValidationTestSelectionMode` | `Default` | `Default`, `EnableAll`, or `DisableAll`. |
| `run_interval` | `Duration` | `60s` | Validation check interval. |
| `stale_run_timeout` | `Duration` | `24h` | Grace period before an active validation run is considered stale. Values below `90s` are raised to `90s` to avoid marking healthy heartbeat-based runs stale. |
| `tests` | `Vec<MachineValidationTestConfig>` | `[]` | Per-test enable/disable overrides. |
| `approved_plugin_registries` | `Vec<String>` | `[]` | Registries allowed for Machine Validation plugin images. Empty denies plugin registration; legacy tests are unaffected. |
| `allowed_plugin_types` | `Vec<String>` | `["container"]` | Plugin execution types allowed for the site. Empty denies plugin registration; the only accepted value is `container`. |
| `allowed_container_plugin_adapters` | `Vec<String>` | `[]` | Named container adapters approved for registration, enablement, and launch authorization. Empty denies named adapters; omission retains the standard NICo contract. `DSXHealthValidation` requires all three `allow_plugin_host_*` settings, including socket approval without GPU-count overrides. Remove it from this list before disabling any required setting. Revocation blocks new launches; running attempts retain liveness reporting. |
| `allow_plugin_host_network` | `bool` | `false` | Allows approved adapters to share the host network namespace. |
| `allow_plugin_host_pid` | `bool` | `false` | Allows approved adapters to share the host PID namespace. |
| `allow_plugin_host_sockets` | `bool` | `false` | Allows approved adapters to connect to explicitly mounted host Unix sockets. Read-only socket mounts still permit protocol requests. |
| `allow_privileged_plugins` | `bool` | `false` | Allows registration of plugins that request the privileged container profile. |
| `allow_full_host_plugins` | `bool` | `false` | Allows registration of privileged plugins that request a writable host-root mount. Each revision still needs separate approval before it can be enabled. |
| `attempt_logs` | `MachineValidationAttemptLogConfig` | enabled, 16 KiB/chunk, 1 MiB/attempt, 30d | Site-wide storage policy for Machine Validation attempt logs. |

### `MachineValidationAttemptLogConfig`

TOML section: `[machine_validation_config.attempt_logs]`.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `true` | Persists plugin stdout/stderr chunks. When false, appended chunks are discarded. |
| `max_chunk_bytes` | `usize` | `16384` | Maximum stored UTF-8 bytes per chunk; must be greater than zero and no more than `16384` when enabled. |
| `max_attempt_bytes` | `usize` | `1048576` | Maximum total stored UTF-8 bytes per attempt; must be at least `max_chunk_bytes` and no more than `1048576` when enabled. |
| `retention` | `Duration` | `30d` | Non-negative retention duration for terminal-attempt logs. Cleanup runs in bounded batches even when Machine Validation is disabled. |

### `BomValidationConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Enable BOM/SKU validation. |
| `ignore_unassigned_machines` | `bool` | `false` | Let machines without a SKU bypass validation. |
| `allow_allocation_on_validation_failure` | `bool` | `false` | Keep machines with assigned SKUs allocatable on validation failure; does not bypass unassigned machines. |
| `find_match_interval` | `Duration` | `5m` | Interval between SKU match attempts. |
| `auto_generate_missing_sku` | `bool` | `false` | Auto-create missing SKUs from expected machines. |
| `auto_generate_missing_sku_interval` | `Duration` | `5m` | Interval between auto-generate attempts. |

### `MqttAuthConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `auth_mode` | `MqttAuthMode` | `None` | `none`, `basic_auth`, or `oauth2`. |
| `oauth2` | `Option<MqttOAuth2Config>` | — | OAuth2 settings (required when `auth_mode` is `oauth2`). |

### `MqttOAuth2Config`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `token_url` | `String` | **required** | OAuth2 token endpoint URL. |
| `scopes` | `Vec<String>` | `[]` | OAuth2 scopes to request. |
| `http_timeout` | `Duration` | `30s` | Token endpoint HTTP timeout. |
| `username` | `String` | `"oauth2token"` | Username in MQTT CONNECT packet. |

### `TracingConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `enabled` | `bool` | `false` | Whether to enable OTLP tracing. |
| `allow_runtime_changes` | `bool` | `true` | Whether tracing may be enabled/disabled at runtime (`nico-admin-cli set tracing-enabled`). |
| `otlp_endpoint` | `Option<String>` | — | The endpoint traces are sent to. The `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` env var takes precedence when set. |

### `LogHistoryConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_megabytes` | `usize` | `128` | Maximum amount of recent log history retained in memory, in MiB. Oldest lines are evicted once the budget is exceeded. |
| `page_size` | `usize` | `500` | Number of lines sent in the initial view and in each scrollback page of the live log viewer. |

### `CredentialsConfig`

The optional `[credentials]` section configures non-secret locations from which
NICo reads operator-managed credentials. Most credentials continue to read the
local environment and file sources before the configured persistent backends.
`ufm_source` controls the policy for UFM credentials, and
`bmc_site_wide_root_source` controls version 0 of the site-wide BMC root.

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `ufm_source` | `UfmCredentialSource` | `local_first` | UFM credential policy. `local_first` reads environment/file entries before falling back to the persistent backend and writes to the backend. `backend` ignores local UFM entries. `local` makes environment/file entries authoritative and rejects persistent-backend UFM mutations. |
| `bmc_site_wide_root_source` | `BmcSiteWideRootSource` | `local_first` | Version 0 site-wide BMC root policy. `local_first` reads environment, then file, before falling back to the persistent backend and writes to the backend. `backend` ignores the local v0 entry. `local` reads environment, then file, with no backend fallback and rejects backend v0 mutations. Versioned roots always use persistent backends. |
| `file` | `Option<CredentialFileSourceConfig>` | — | Watched JSON or YAML static-credential file (see [CredentialFileSourceConfig](#credentialfilesourceconfig)). When present, it replaces the legacy file source selected by `CARBIDE_CREDENTIALS_FILE_*`; the environment source remains first when enabled. |

When `ufm_source = "local"` and InfiniBand management is enabled, startup
requires a local `ufm_auth_by_fabric` entry for every configured fabric unless
that fabric sets `auth = "client_certificate"`. For `auth = "token"`, the first
local entry found must have a non-blank password. The mode is all-or-nothing:
NICo does not fall back to Vault or Postgres for a missing or blank required
fabric credential. When `ufm_source` is omitted, `local_first` preserves the
pre-existing local-override behavior.

When `bmc_site_wide_root_source = "local"`, readers report a missing local
version 0 as unavailable without falling back to a persistent backend. With
DPF enabled, Core requires local v0 before startup on both fresh and existing
sites whenever v0 is current or the current target cannot be resolved. This
prevents a rolling update from activating local ownership while an older
replica can still register a DPU that uses the shared credential. On a transient
rotation-target read failure, a present local v0 permits startup and retry.
NICo keeps the original shared DPF Secret value once published. If the local v0
entry disappears, restore the original value.
The setting does not affect versioned site-wide BMC roots,
per-device BMC credentials, or BMC rotation.

Treat a local version 0 value as bootstrap and ingestion input. Watched reload
may add or correct it before any managed device begins using version 0. After
ingestion starts, keep it unchanged: changing only the read source does not
update BMC hardware or credential-convergence records. Use coordinated BMC
credential rotation to advance to a backend-managed version. On DPF sites,
follow the
[shared credential rotation prerequisites](../../../../docs/manuals/dpf.md#rotate-a-dpu-that-uses-the-shared-secret)
before staging a new target.

#### Environment credential source

The environment source is disabled by default. Set
`CARBIDE_CREDENTIALS_ENV_ENABLED=true` on the `nico-api` process to enable it;
the only accepted boolean values are `true` and `false`. The optional
`CARBIDE_CREDENTIALS_ENV_PREFIX` overrides the default
`CARBIDE_STATIC_CREDENTIAL_` prefix. Trailing underscores are removed from the
configured prefix, then `__` separates each nested field.

For example, these variables provide both fields required for the `default`
UFM fabric using the default prefix:

```bash
export CARBIDE_CREDENTIALS_ENV_ENABLED=true
export CARBIDE_STATIC_CREDENTIAL__UFM_AUTH_BY_FABRIC__DEFAULT__USERNAME=ignored-for-token-or-certificate-auth
export CARBIDE_STATIC_CREDENTIAL__UFM_AUTH_BY_FABRIC__DEFAULT__PASSWORD=ufm-token-or-empty
```

With `auth = "token"`, the password must be a nonblank UFM token. With
`auth` unset, an empty or whitespace-only password selects the default SPIFFE
client certificate. With `auth = "client_certificate"`, the enabled environment
source still parses these variables at startup, but NICo skips the fabric's
credential lookup.

Environment credentials are snapshotted at process startup. Changing them
requires restarting `nico-api`; use the watched file source for supported
live-reload workflows. The site-wide BMC root version 0 has the bootstrap-only
boundary described above. With `ufm_source = "local_first"`, an environment entry
overrides the corresponding file and persistent-backend entries. With
`ufm_source = "local"`, every configured fabric must be present in the enabled
environment/file sources unless it sets `auth = "client_certificate"`; an
explicit token entry must have a non-blank password.

For version 0 of the site-wide BMC root, the environment entry likewise
precedes the file entry in `local_first` and `local` modes. Versioned roots do
not use either local source.

### `CredentialFileSourceConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `path` | `PathBuf` | **required** | Absolute or working-directory-relative path to a JSON or YAML credential file. The file must exist and parse at startup. |
| `poll_interval` | `Duration` | `60s` | Nonzero interval used in addition to filesystem events to detect projected-Secret replacements. Startup rejects zero. |

The watcher keeps the last valid snapshot when a reload fails. A UFM-only YAML
file has the following shape; both `username` and `password` are required. With
`auth = "token"`, the password is a nonblank UFM token. With `auth` unset, an
empty or whitespace-only password selects the default SPIFFE client certificate
and any other password is the UFM token. A fabric with
`auth = "client_certificate"` still has this entry parsed by the enabled file
source, but NICo skips the fabric's credential lookup:

```yaml
ufm_auth_by_fabric:
  default:
    username: ignored-for-token-or-certificate-auth
    password: ufm-token-or-empty
```

A sparse file may instead contain only version 0 of the site-wide BMC root:

```yaml
bmc_site_wide_root:
  username: root
  password: example
```

With `bmc_site_wide_root_source = "local"`, the watched Kubernetes Secret may
supply or correct this value before ingestion without restarting NICo. Do not
change it after a managed device begins using version 0; use coordinated BMC
rotation to advance to a backend-managed version instead. DPF sites must
meet the [shared credential rotation prerequisites](../../../../docs/manuals/dpf.md#rotate-a-dpu-that-uses-the-shared-secret)
before staging a new target. Use a Kubernetes Secret for credential data.

### `SecretsConfig`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `kms` | `KmsConfig` | **required** | KMS backend configuration (see [KmsConfig](#kmsconfig)). |
| `routing` | `HashMap<String, String>` | **required** | Maps path prefixes to the `kek_id` that encrypts new writes under them, longest prefix winning. A `/` catch-all entry is required. Reads never consult routing — every stored row records the KEK that wrote it. |
| `backends` | `Vec<CredentialBackend>` | `[vault]` | The persistent-backend read order, highest priority first (first match wins). Enabled local overrides are normally tried first. Source policies may make selected local entries authoritative or suppress them. |
| `writer` | `CredentialBackend` | `vault` | Where new credential writes go. Set to `postgres` to send new writes to the journal; independent of `backends`. Mutations are rejected for credentials whose source policy is `local`. |
| `import_from` | `Option<ImportSource>` | — | A source backend to import secrets from at startup. Only `vault` is supported. The import excludes the `ufm/` subtree when `credentials.ufm_source = "local"`, and only the unversioned site-wide BMC root when `credentials.bmc_site_wide_root_source = "local"`. An excluded-only import still records completion. Unset means a fresh site with nothing to import. While set, startup requires the Vault connection settings, even after the import has completed. |
| `import_approach` | `ImportApproach` | `missing_only` | How to treat secrets that already exist in Postgres during import. |

### `KmsConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `active` | `String` | **required** | The provider that wraps DEKs for new writes. |
| `providers` | `HashMap<String, ProviderConfig>` | **required** | Named provider configurations (see [ProviderConfig](#providerconfig)). |

### `ProviderConfig`

Each entry in `providers` is tagged by `type`. Unknown fields are rejected.

| Field | Type | Default | Description |
| ----- | ---- | ------- | ----------- |
| `type` | `"integrated"`, `"transit"`, or `"kmip"` | **required** | `integrated` holds key material in the NICo process; `transit` wraps and unwraps DEKs in Vault/OpenBao Transit so KEK material never leaves the KMS; `kmip` wraps and unwraps DEKs with the Encrypt and Decrypt operations of a KMIP 1.4 server holding a non-exportable AES-256 key. |
| `keys` (`integrated`) | `HashMap<String, KeySource>` | **required, non-empty** | Maps each `kek_id` to where its base64-encoded 256-bit key loads from: `{ env = "NAME" }`, `{ file = "/path" }`, or `{ value = "<base64>" }`. Each key must decode to exactly 32 bytes; a missing variable or unreadable file fails the boot, and a key file readable by group or others logs a warning. Inline `value` is development/test-only because the config is logged at startup and shown on the admin web page. |
| `keys` (`transit`) | `Vec<String>` | **required** | Transit key names this provider answers for. |
| `transit_mount` (`transit`) | `Option<String>` | `"transit"` | Secrets-engine mount path. Transit requires a static token in `VAULT_TOKEN`; the Kubernetes service-account login flow is not supported for Transit. |
| `endpoint` (`kmip`) | `String` | **required** | `host:port` or `[v6-literal]:port` of the KMIP TLS listener; the host must be a DNS name or IP address, an IPv6 literal must be bracketed, and the port defaults to 5696 when omitted. |
| `server_name` (`kmip`) | `Option<String>` | host part of `endpoint` | Name the server certificate must match. A DNS name is also sent as SNI; an IP address is matched against the certificate's IP SANs without SNI. |
| `ca_bundle` (`kmip`) | `PathBuf` | **required** | PEM bundle of the CA certificates trusted to sign the server certificate; system roots are never used. |
| `client_cert` (`kmip`) | `PathBuf` | **required** | PEM client certificate chain presented to the server. |
| `client_key` (`kmip`) | `PathBuf` | **required** | PEM private key (PKCS#8, PKCS#1, or SEC1) for `client_cert`. |
| `keys` (`kmip`) | `HashMap<String, String>` | **required, non-empty** | Maps each `kek_id` to the KMIP Unique Identifier of an existing, Active AES-256 key with Encrypt and Decrypt usage. Startup verifies the server lists KMIP 1.4 and both operations, checks every key's state, algorithm, length, and usage mask, and probes a wrap and unwrap; any failure names the field and fails the boot. |
| `connect_timeout` (`kmip`) | `Duration` | `5s` | Per-attempt bound on reading the TLS files, the TCP connect, and the TLS handshake together. At most `60s`. |
| `request_timeout` (`kmip`) | `Duration` | `10s` | Per-attempt bound on writing a request and reading its complete response; also bounds waiting for the shared connection. At most `120s`. |

### `CertificatesConfig`

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `use_cert_manager` | `bool` | `false` | Issue and renew Scout and DPU certificates using cert-manager. Requires `[tls] root_cafile_path`. Independent of UFM issuance. |
| `use_cert_manager_ufm` | `bool` | `false` | Issue UFM certificates using cert-manager independently of machine issuance. Requires `[tls] root_cafile_path` and approval policy allowing UFM DNS SANs. When false, UFM uses the configured Vault certificate backend. |
| `cert_manager` | `Option<cert_manager::Config>` | — | Optional Kubernetes signer overrides. When omitted, the [machine cert-manager defaults](#machine-cert-manager-settings) apply. |
| `backend` | `CertBackendKind` | `shared_vault` | Vault backend for each certificate type whose cert-manager flag is false: `shared_vault` reuses the credential store's Vault client (one client, one token lease), `dedicated_vault` uses a separately-configured Vault. Ignored only when both cert-manager flags are true. |
| `dedicated_vault` | `Option<DedicatedVaultSettings>` | — | Connection settings for a dedicated certificate Vault (see [DedicatedVaultSettings](#dedicatedvaultsettings)). Required when `backend = "dedicated_vault"` and either certificate type uses Vault, ignored when both cert-manager flags are true. |

### Machine cert-manager settings

These fields live under `[certificates.cert_manager]`.

To enable issuance with the defaults, set only:

```toml
[certificates]
use_cert_manager = true
use_cert_manager_ufm = false
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `namespace` | `String` | `forge-system` | Non-empty namespace for CertificateRequests. The API service account needs `create`, `get`, and `delete` on `certificaterequests` in this namespace. Helm sets it to the deployed API namespace. |
| `issuer_name` | `String` | `site-issuer` | Non-empty name of an existing issuer in `cert-manager.io`, chaining to the same site CA trusted by the API, Scout, and DPU agents. |
| `issuer_kind` | `IssuerKind` | `ClusterIssuer` | Accepts `ClusterIssuer` or `Issuer`; an `Issuer` must be in `namespace`. |
| `request_timeout_secs` | `u64` | `120` | Issuance deadline including Kubernetes creation, in seconds; accepts `1` through `600`. Cleanup has a separate wait bounded by the same duration, so with API admission enabled, `api_admission_control.max_execution_time` must be at least twice this value. |
| `max_ttl` | `Duration` | `720h` | Whole-second duration of at least the maximum agent renewal interval plus one day of grace (`8d` with the seven-day renewal maximum), in human-readable format (for example `720h`). Caps machine and explicit UFM lifetimes; set it to the existing Vault PKI role's maximum when migrating. |

The two flags are independent and require an API restart to change provider
selection. Both use the same `[certificates.cert_manager]` signer settings,
which are ignored only when both flags are false. Enable UFM issuance only
after approval policy allows its DNS SANs as well as its issuer, identity,
namespace, usages, and requested lifetime.

The API uses Kubernetes client configuration (in-cluster service account or
kubeconfig). Its issuer must be ready and its CertificateRequests must be
approved by the cluster's cert-manager approval policy. The Helm chart defaults
`global.certificate.useCertManager` and `global.certificate.useCertManagerUfm`
to `false`; enabling either renders these settings
using the API namespace (defaulting to the Helm release namespace, overridden by
`nico-api.namespaceOverride`), with `nico-api.machineCertificates.issuerRef` defaulting
to `ClusterIssuer/site-issuer`. These chart values can be overridden. A custom
`configFiles.nicoApiConfig` replaces the chart's generated configuration; the
site configuration is merged over the global configuration, followed by the
binary's environment overrides.
The API chart grants the request permissions regardless of the Helm switch, so
enabling the provider in the site configuration requires no Helm flag change.
If site-config requests use a different namespace than the API, grant the API
service account request permissions there, or override
`certificates.cert_manager.namespace` to match the API namespace.

For each machine or UFM certificate requested from cert-manager, the API generates a P-256 key in memory and
submits only a CSR. The SPIFFE URI is always included using
`spiffe_trust_domain` and `spiffe_machine_base_path`; it has no separate feature
flag. Node bearer-token authentication settings do not control this SAN.
Machine lifetimes retain the randomized Vault default of 432 through 719 hours,
capped by `max_ttl`. UFM requests include their existing DNS SANs and an explicit
365-day lifetime, also capped by `max_ttl`. Explicit TTLs must be whole-second
durations meeting the same minimum as `max_ttl`; DNS SANs are comma-separated,
with whitespace trimmed. The lifetime bound includes one day beyond the maximum
agent renewal interval to allow for polling delays and retries.
The API
validates the returned key, SPIFFE identity, usages, lifetime, and trust chain
against `[tls] root_cafile_path`, then returns the existing certificate/key/CA
response format. The signing issuer must preserve the requested machine usages
and provide any intermediate certificates needed to verify the leaf against the
configured trust bundle. The issuer CA field is optional; when absent, the
returned issuing-CA bytes are empty and trust verification is still required.
Certificates with less than the minimum lifetime remaining are rejected,
including when an issuer shortens the requested lifetime.
The upper expiry bound allows five minutes of issuer/API clock skew beyond
the requested lifetime. The minimum remaining lifetime and trust-chain
verification are still enforced without this allowance.

After success, failure, or timeout, the API submits a deletion request and waits
only for Kubernetes' acknowledgement, without waiting for finalizers. This wait
has a separate `request_timeout_secs` deadline. Failure or cleanup timeout
logs a warning without discarding a successfully issued certificate.
Cancellation or process death may leave a public CSR for
operator cleanup. Requests have UUID names and the `nico.nvidia.com/machine-id`
label for filtering by machine; UFM requests instead use the
`nico.nvidia.com/fabric` label. Issuance failures are returned to the caller;
they do not fall back to Vault. Provider selection does not change service
transport Certificate resources, Secrets, or mounts. Vault credential and KMS
backends remain independently configured.

### `DedicatedVaultSettings`

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `address` | `String` | **required, non-empty** | Vault address, e.g. `https://vault-certs.example:8200`. |
| `pki_mount_location` | `String` | **required, non-empty** | PKI secrets-engine mount path on the target Vault. |
| `pki_role_name` | `String` | **required, non-empty** | PKI role used to sign leaf certificates. |
| `token` | `Option<String>` | — | Token for root-token auth; required only when the pod has no Kubernetes service-account token. |
| `vault_cacert` | `Option<String>` | — | CA bundle that signs the target Vault's TLS cert. Defaults to the site root / `VAULT_CACERT`. |
