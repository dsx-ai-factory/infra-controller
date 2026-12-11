# BMC Driver Platform

The BMC Driver Platform is the modular Redfish driver architecture that replaces `libredfish` for stateful BMC operations in NVIDIA Infra Controller (NICo). It separates capability contracts, compiled vendor drivers, declarative platform-selection rules, runtime connection management, and live-BMC validation into dedicated crates built on `nv-redfish`.

`libredfish` is the legacy BMC client path and is scheduled for removal. For site configuration, enabling `bmc_backend = "drivers"`, and deployment overrides, refer to [BMC Drivers Configuration](../../configuration/bmc-drivers.md). For adding new drivers and running live validation with `bmc-validate`, refer to [Adding Support for New Hardware](../../development/new_hardware_support.md).

## Architecture Overview

NICo splits BMC driver responsibilities across five workspace crates:

| Crate | Path | Responsibility |
| --- | --- | --- |
| `bmc-platform` | `crates/bmc-platform/` | Capability traits, `PlatformIdentity` projection types, `IdentityMatcher` and `Precedence` rules, `Quirk` definitions, `DriverOutcome` / `OperationReference`, and `PlatformError`. Contains no transport, credentials, or API-model types. |
| `bmc-drivers` | `crates/bmc-drivers/` | Compiled standard and vendor capability drivers, the `drivers!` catalogue (`Driver`, `Drivers`, `SelectedDrivers`), built-in platform rules, and deterministic rule resolution with BLAKE3 hashing. |
| `bmc-runtime` | `crates/bmc-runtime/` | Runtime endpoint wiring (`BmcRef`, `ConnectedBmc`), `PlatformIdentity` projection from stored `EndpointExplorationReport` records, `ConnectionManager` and `DriverConnector` connection pools, credential leasing, `ConsoleSpec` resolution, and IPMI fallback hooks. |
| `bmc-backend` | `crates/bmc-backend/` | Migration routing layer (`BmcConnector`, `BackendBmc`) that dispatches moved BMC operations to either the driver platform (`bmc_backend = "drivers"`) or legacy `libredfish` (`bmc_backend = "libredfish"`). Removed once `libredfish` retires. |
| `bmc-driver-validator` | `crates/bmc-driver-validator/` | Standalone live-BMC validation binary (`bmc-validate`) that exercises the compiled drivers through `bmc-runtime` against real hardware. |

### Request Flow

```text
Stored EndpointExplorationReport
  -> bmc-runtime::platform_identity() -> PlatformIdentity
  -> bmc-drivers::Drivers::select(rules, identity) -> ResolvedSelection
       (per-capability DriverMap + additive Quirks + BLAKE3 SelectionHash)
  -> bmc-runtime::DriverConnector
       -> nv-redfish pooled HTTPS client (direct or through nico-bmc-proxy)
       -> EndpointIpmiOps (for drivers that restart or reset over IPMI)
  -> Selected capability driver executes Redfish or IPMI operation
  -> DriverOutcome (completed immediately, or OperationReference for async task/job)
```

`nv-redfish` is the sole Redfish transport for the driver platform: stateless drivers navigate resources through typed `nv-redfish` wrappers and advertised actions on `OpCx` rather than issuing raw HTTP requests or hand-building Redfish URIs.

## Capabilities

A capability represents one cohesive BMC operation domain with its own Rust trait in `crates/bmc-platform/src/capabilities/` and its own slot in `DriverMap`. Every capability resolves independently, so a platform rule overrides only the capabilities where a vendor or model deviates from standard Redfish.

| Capability (`wire name`) | Default When No Rule Matches | Scope |
| --- | --- | --- |
| `power` | `standard` | Power state, boot progress, reset actions, AC power cycle support, chassis reset |
| `bmc_control` | `standard` | BMC reset, factory reset, NTP and UTC time configuration, IPMI over LAN, host management network access, manager settings |
| `bios` | `standard` | BIOS and UEFI attribute inspection and updates, infinite boot, UEFI password changes, BIOS reset |
| `boot_order` | `standard` | Boot interface ordering, persistent and one-time boot overrides |
| `secure_boot` | `standard` | UEFI Secure Boot status, enable/disable toggles, platform key enrollment |
| `lockdown` | `unsupported` | Host and BMC lockdown status and enable/disable controls |
| `accounts` | `standard` | BMC account listing, creation, deletion, password changes, lockout policy |
| `firmware` | `standard` | Firmware inventory reads, multipart and SimpleUpdate firmware flashing |
| `storage` | `unsupported` | Boot storage controller inspection, drive sanitization, boot volume creation (for example, Dell BOSS) |
| `dpu` | `unsupported` | DPU NIC mode, host and BMC rshim control, host privilege level |
| `attestation` | `standard` | SPDM `ComponentIntegrity` discovery, certificate chains, signed measurement collection |
| `console` | `unsupported` | Serial-over-LAN (SOL) setup and `ConsoleSpec` transport descriptors for `ssh-console` |
| `super_nic` | `unsupported` | SuperNIC east-west control inspection and configuration, and MAC address lookup |

Five capabilities—`lockdown`, `storage`, `dpu`, `console`, and `super_nic`—have no spec-standard Redfish behavior and therefore no compiled `standard` driver. On hardware that no rule matches for those capabilities, they resolve to `unsupported`, and callers fail with `CatalogError::Unsupported` before issuing any network I/O.

Drivers that write BIOS attributes (`bios`, `lockdown`, `console`, `boot_order`, and `power`) also expose `reserved_bios_attributes()`. `SelectedDrivers::reserved_bios_attributes()` takes the union of those patterns so user BIOS profiles do not overwrite driver-managed attributes.

## Platform Identity Projection

Instead of branching on a single vendor enum, driver selection matches declarative rules against a structured `PlatformIdentity` projected by `bmc-runtime::platform_identity()` from a BMC's stored `EndpointExplorationReport`:

- **`service_root`**: Redfish `Vendor`, `Product`, and `Oem` object keys (for example, `Ami` or `Dell`).
- **`manager`**: First reported manager's `id`, `model`, `firmware` version, and all network interface `mac_addresses`.
- **`system`**: Primary `ComputerSystem` resource's `id`, `manufacturer`, `model`, `sku`, `part_number`, and `bios_version`.
- **`chassis`**: `id`, `manufacturer`, `model`, and `part_number` of every reported `Chassis` resource.
- **`firmware_inventory`**: `id` and normalized `version` of every non-drive `FirmwareInventory` entry.

During initial onboarding of an unexplored BMC (for example, rotating a factory password before full exploration), `bmc-runtime` projects a `ServiceRootIdentity` directly from the live Redfish service root and falls back to `Chassis` manufacturer only when the service root omits both `Vendor` and `Product` (as power shelves do).

## Rule-Based Selection, Precedence, and Quirks

Compiled rules live in `crates/bmc-drivers/src/rules.rs`. Site-local overrides configured in `bmc_driver_rules` layer on top of those compiled rules at startup.

### Precedence Order

A rule does not declare a manual priority number. For compiled rules, `derived_precedence()` computes rank from the most specific `IdentityField` the rule examines. Deployment overrides always outrank every compiled rule:

| Rank (lowest to highest) | Precedence Level | Fields That Produce This Rank |
| --- | --- | --- |
| 1 | `standard_default` | Empty matcher list (catch-all) |
| 2 | `vendor_manufacturer` | `service_root_vendor`, `service_root_oem_key`, `system_manufacturer`, `chassis_manufacturer` |
| 3 | `bmc_product_manager` | `service_root_product`, `manager_model` |
| 4 | `exact_system_identity` | `system_id`, `manager_id`, `system_model`, `system_sku`, `system_part_number`, `chassis_id`, `chassis_model`, `chassis_part_number` |
| 5 | `deployment_override` | Any configured `bmc_driver_rules` entry without `manager_mac_address` |
| 6 | `deployment_bmc_override` | Any configured `bmc_driver_rules` entry matching `manager_mac_address` |

Version fields (`manager_firmware`, `system_bios_version`, and `firmware_inventory`) contribute to matcher count without raising a rule's precedence tier on their own.

### Tie-Breaking and Ambiguity

For each capability independently, `Rules::resolve()` filters matching rules that set a selection for that capability:

1. The highest `Precedence` level wins.
1. Within the same `Precedence` level, the rule with the most matchers wins.
1. If two or more matching rules tie on both `Precedence` and matcher count for the same capability, selection fails with `SelectionError::Ambiguous`, naming the capability, precedence level, and tied rule IDs.

Capabilities that no matching rule selects keep their entry from `Drivers::default_map()` (`standard` or `unsupported`).

### Additive Quirks

Unlike capability drivers (where one winning rule decides each slot), `Quirk` flags in `crates/bmc-platform/src/quirk.rs` are **additive**: the resolved `quirks` set is the union of quirks from every rule whose matchers match the BMC. Drivers check `OpCx::has_quirk()` at specific deviation points (such as using IPMI instead of Redfish for host restarts when `redfish_restart_cuts_dpu_power` applies, or handling firmware-version-specific BIOS attribute spellings on BlueField DPUs) without duplicating entire driver implementations.

### Deterministic Rule Hashing

`Rules::new()` canonicalizes and validates all rules (rejecting duplicate IDs, empty rules, invalid version bounds, unknown drivers, wrong-capability drivers, and `manager_mac_address` in compiled rules) and computes a deterministic BLAKE3 `SelectionHash`. Every `ResolvedSelection` records this hash so operators and runtime logs can trace which exact rule set produced a BMC's driver map.

## Runtime Execution and Backend Routing

### `bmc-backend` Migration Layer

`crates/bmc-backend/` exposes `BmcConnector` and `BackendBmc` to NICo services—including Site Explorer, the machine, switch, power-shelf, and SPDM controllers, pre-ingestion, credential rotation, and component manager.

Both `crates/bmc-backend/` and the `bmc_backend` configuration setting exist only for the migration off `libredfish`. They will be removed once `libredfish` is retired and all BMC operations run on the driver platform unconditionally. For operational prerequisites and rollout details when switching `bmc_backend`, refer to [Prerequisites and Behavioral Differences](../../configuration/bmc-drivers.md#prerequisites-and-behavioral-differences).

### Connection Pools (`DriverPools`)

`DriverConnector` maintains two `nv-redfish` HTTP pools:

- **`routed` pool**: Handles operations that authenticate with a BMC's stored root credentials (directly, or through `nico-bmc-proxy` when `bmc_proxy` is enabled).
- **`direct` pool**: Dials BMCs directly without `nico-bmc-proxy` for explicit-credential flows (such as factory password rotation and component-manager compute-tray operations) and anonymous service-root probes.

IPMI fallback operations (`EndpointIpmiOps`) dial the BMC directly without `nico-bmc-proxy`.

### Asynchronous Operations and Console Specs

Drivers return a `DriverOutcome` describing whether an action completed inline or started asynchronous work on the BMC, represented as an `OperationReference`:

- `OperationReference::RedfishTask` for standard Redfish `TaskService` tasks.
- `OperationReference::VendorJob` for vendor-specific job queues (such as Dell iDRAC lifecycle jobs).

State controllers poll completion and cancel work through `bmc-backend` status helpers without inspecting vendor-specific URIs.

For serial console access, `nico-api` resolves the BMC's `ConsoleSpec` through `DriverConnector::console_spec()` when `bmc_backend = "drivers"` is active and returns it in `BmcMetaDataGetResponse` for `ssh-console`.

## Related Documentation

- [BMC Drivers Configuration](../../configuration/bmc-drivers.md) — Site configuration for `bmc_backend`, `bmc_driver_rules`, and `nico-admin-cli site-explorer drivers`.
- [Adding Support for New Hardware](../../development/new_hardware_support.md) — Authoring drivers in `bmc-drivers` and validating real BMCs with `bmc-validate`.
- [Redfish Workflow](../redfish_workflow.md) — End-to-end BMC discovery, pairing, provisioning, and monitoring.
- [Redfish Endpoints Reference](endpoints_reference.md) — Redfish resources and response fields NICo reads and writes.
