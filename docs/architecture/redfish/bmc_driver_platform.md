# BMC Driver Platform

NVIDIA Infra Controller (NICo) is replacing the deprecated `libredfish` backend with the BMC Driver Platform, built on `nv-redfish`. All new hardware support belongs on this platform.

NICo selects a driver for each group of BMC operations independently. For example, a server can use a vendor-specific driver for boot order and the standard Redfish driver for power control.

## Architecture Overview

NICo splits BMC driver responsibilities across five workspace crates:

| Crate                  | Path                           | Responsibility                                                                                                                                                                                                       |
| ---------------------- | ------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bmc-platform`         | `crates/bmc-platform/`         | Capability traits, identity and matcher types, quirks, operation outcomes, and errors. Contains no transport implementation, credentials, or API-model types.                                                        |
| `bmc-drivers`          | `crates/bmc-drivers/`          | Compiled standard and vendor capability drivers, the `drivers!` catalogue (`Driver`, `Drivers`, `SelectedDrivers`), built-in platform rules, and deterministic rule resolution with BLAKE3 hashing.                  |
| `bmc-runtime`          | `crates/bmc-runtime/`          | Runtime endpoint wiring (`BmcRef`, `ConnectedBmc`), `PlatformIdentity` projection from stored `EndpointExplorationReport` records, `ConnectionManager` and `DriverConnector` connection pools, credential leasing, `ConsoleSpec` resolution, and IPMI fallback hooks. |
| `bmc-backend`          | `crates/bmc-backend/`          | Routes migrated operations to the selected backend through `BmcConnector` and `BackendBmc`.                                                                                                                          |
| `bmc-driver-validator` | `crates/bmc-driver-validator/` | Standalone live-BMC validation binary (`bmc-validate`) that exercises the compiled drivers through `bmc-runtime` against real hardware.                                                                                |

### Request Flow

For a migrated mutation on an explored BMC with `bmc_backend = "drivers"`, the request follows this path:

```text
Caller -> bmc_backend::BmcConnector (routes to DriverConnector when bmc_backend = "drivers")
  -> bmc_runtime::DriverConnector
       -> loads stored EndpointExplorationReport
       -> bmc_runtime::platform_identity() -> PlatformIdentity
       -> bmc_drivers::Drivers::select(rules, identity) -> ResolvedSelection
            (per-capability DriverMap + additive quirks + BLAKE3 SelectionHash)
       -> nv-redfish pooled HTTPS client (direct or through nico-bmc-proxy)
       -> EndpointIpmiOps (for drivers that restart or reset over IPMI)
  -> Selected capability driver executes Redfish or IPMI operation
  -> DriverOutcome (complete, or accepted with one or more operation references)
```

Drivers normally navigate Redfish resources through typed `nv-redfish` wrappers and advertised actions on the operation context (`OpCx`). Some firmware prevents that discovery. For example, a factory BMC can refuse account reads until a password change, and a BlueField DPU in NIC mode can refuse BIOS reads. The affected drivers use narrowly scoped URI workarounds for those writes.

## Capabilities

A capability represents one cohesive BMC operation domain with its own Rust trait in `crates/bmc-platform/src/capabilities/` and its own slot in `DriverMap`. Every capability resolves independently, so a platform rule overrides only the capabilities where a vendor or model deviates from standard Redfish.

| Capability (`wire name`) | Default When No Rule Matches | Scope                                                                                                                                    |
| ------------------------ | ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `power`                  | `standard`                   | Power state, boot progress, reset actions, AC power cycle support, chassis reset                                                         |
| `bmc_control`            | `standard`                   | BMC reset, factory reset, NTP and UTC time configuration, IPMI over LAN, host management network access, manager settings                |
| `bios`                   | `standard`                   | BIOS and UEFI attribute inspection and updates, infinite boot, UEFI password changes, BIOS reset                                         |
| `boot_order`             | `standard`                   | Boot interface ordering, persistent and one-time boot overrides                                                                          |
| `secure_boot`            | `standard`                   | UEFI Secure Boot status, enable/disable toggles, platform key enrollment                                                                 |
| `lockdown`               | `unsupported`                | Host and BMC lockdown status and enable/disable controls                                                                                 |
| `accounts`               | `standard`                   | BMC account listing, creation, deletion, password changes, lockout policy                                                                |
| `firmware`               | `standard`                   | Firmware inventory reads, multipart and SimpleUpdate firmware flashing                                                                   |
| `storage`                | `unsupported`                | Boot storage controller inspection, drive sanitization, boot volume creation (for example, Dell BOSS)                                    |
| `dpu`                    | `unsupported`                | DPU NIC mode, host and BMC rshim control, host privilege level                                                                           |
| `attestation`            | `standard`                   | SPDM `ComponentIntegrity` discovery, certificate chains, signed measurement collection                                                   |
| `console`                | `unsupported`                | Serial-over-LAN (SOL) setup and `ConsoleSpec` transport descriptors for `ssh-console`                                                    |
| `super_nic`              | `unsupported`                | SuperNIC east-west control inspection and configuration, and MAC address lookup                                                          |

Looking up an `unsupported` capability returns `CatalogError::Unsupported` without sending the operation. Connection setup can still fetch the service root. The caller decides whether to fail or skip the operation. For example, the machine controller tolerates unsupported console setup during host platform configuration. A selected driver can also return `PlatformError::Unsupported` for an individual operation.

Drivers that write BIOS attributes (`bios`, `lockdown`, `console`, `boot_order`, and `power`) also expose `reserved_bios_attributes()`. `SelectedDrivers::reserved_bios_attributes()` takes the union of those patterns so user BIOS profiles do not overwrite driver-managed attributes.

## Platform Identity Projection

`bmc_runtime::platform_identity()` projects these fields from a BMC's stored `EndpointExplorationReport` into a `PlatformIdentity`:

- **`service_root`**: Redfish `Vendor`, `Product`, and `Oem` object keys (for example, `Ami` or `Dell`).
- **`manager`**: First reported manager's `id`, `model`, `firmware` version, and the available Ethernet MAC addresses reported on that manager.
- **`system`**: Primary `ComputerSystem` resource's `id`, `manufacturer`, `model`, `sku`, `part_number`, and `bios_version`.
- **`chassis`**: `id`, `manufacturer`, `model`, and `part_number` of every reported `Chassis` resource.
- **`firmware_inventory`**: `id` and optional `version` of every non-drive `FirmwareInventory` entry. Exploration normalizes some versions before projection, for example by removing Lenovo build prefixes and the GB200 `GB200Nvl-` prefix.

During initial onboarding of an unexplored BMC (for example, rotating a factory password before full exploration), `bmc-runtime` projects a `ServiceRootIdentity` directly from the live Redfish service root and attempts a `Chassis` lookup for `ChassisManufacturer` only when the service root lacks both `Vendor` and `Product` (as power shelves do).

## Rule-Based Selection, Precedence, and Quirks

Compiled rules live in `crates/bmc-drivers/src/rules.rs`. Site-local overrides configured in `bmc_driver_rules` layer on top of those compiled rules at startup.

### Precedence Order

A rule does not declare a manual priority number. For compiled rules, `derived_precedence()` computes rank from the most specific `IdentityField` the rule examines. Deployment overrides always outrank every compiled rule:

| Rank (lowest to highest) | Precedence Level          | Fields That Produce This Rank                                                                                                                 |
| ------------------------ | ------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| 1                        | `standard_default`        | Empty matcher list (catch-all) or only version matchers                                                                                       |
| 2                        | `vendor_manufacturer`     | `service_root_vendor`, `service_root_oem_key`, `system_manufacturer`, `chassis_manufacturer`                                                  |
| 3                        | `bmc_product_manager`     | `service_root_product`, `manager_model`                                                                                                       |
| 4                        | `exact_system_identity`   | `system_id`, `manager_id`, `system_model`, `system_sku`, `system_part_number`, `chassis_id`, `chassis_model`, `chassis_part_number`           |
| 5                        | `deployment_override`     | Any configured `bmc_driver_rules` entry without `manager_mac_address`                                                                         |
| 6                        | `deployment_bmc_override` | Any configured `bmc_driver_rules` entry matching `manager_mac_address`                                                                        |

Version fields (`manager_firmware`, `system_bios_version`, and `firmware_inventory`) contribute to matcher count without raising a rule's precedence tier on their own.

### Tie-Breaking and Ambiguity

For each capability independently, `Rules::resolve()` filters matching rules that set a selection for that capability:

1. The highest `Precedence` level wins.
1. Within the same `Precedence` level, the rule with the most matchers wins.
1. If two or more rules share the highest rank and matcher count for the same capability, selection fails with `SelectionError::Ambiguous`, naming the capability, precedence level, and tied rule IDs.

Capabilities that no matching rule selects keep their entry from `Drivers::default_map()` (`standard` or `unsupported`).

### Additive Quirks

Unlike capability drivers (where one winning rule decides each slot), `Quirk` flags in `crates/bmc-platform/src/quirk.rs` are **additive**: the resolved `quirks` set is the union of quirks from every rule whose matchers match the BMC. Drivers check `OpCx::has_quirk()` at specific deviation points (such as using IPMI instead of Redfish for host restarts when `redfish_restart_cuts_dpu_power` applies, or handling firmware-version-specific BIOS attribute spellings on BlueField DPUs) without duplicating entire driver implementations.

### Deterministic Rule Hashing

`Rules::new()` validates the rule structure, puts the rules and matchers in canonical order, and computes a deterministic BLAKE3 `SelectionHash`. `Drivers::validate_rules()` checks each driver against the capability catalogue. Every `ResolvedSelection` records the hash of the entire rule set, not just the rules that matched that BMC.

## Runtime Execution and Backend Routing

### Backend Migration Layer

`crates/bmc-backend/` exposes `BmcConnector` and `BackendBmc` to NICo services—including Site Explorer, the machine, switch, power-shelf, and SPDM controllers, pre-ingestion, credential rotation, and component manager.

The `bmc-backend` crate and the `bmc_backend` configuration key exist only for the migration off `libredfish`. They let sites keep using the deprecated `libredfish` backend while they validate `bmc_backend = "drivers"`. Once migration to the BMC Driver Platform is complete, NICo will remove `libredfish`, the `bmc-backend` routing layer, and the `bmc_backend` key.

The switch applies only to migrated operations. Site Explorer, for example, uses `nv-redfish` directly for inventory collection under either setting. For connection requirements and exceptions, refer to [Prerequisites and Behavioral Differences](../../configuration/bmc-drivers.md#prerequisites-and-behavioral-differences).

### Connection Pools

`DriverConnector` uses two `nv-redfish` pool handles (`DriverPools`). They share a pool when the site disables `nico-bmc-proxy`:

- **`routed` pool**: Handles operations that authenticate with a BMC's stored root credentials (directly, or through `nico-bmc-proxy` when `bmc_proxy` is enabled).
- **`direct` pool**: Dials BMCs directly without `nico-bmc-proxy` for explicit-credential flows (such as factory password rotation and component-manager compute-tray operations) and anonymous service-root probes.

IPMI fallback operations (`EndpointIpmiOps`) dial the BMC directly without `nico-bmc-proxy`.

### Asynchronous Operations and Console Specs

Drivers return `DriverOutcome::complete()` when a mutation finishes inline or the requested state already holds. For asynchronous work, `DriverOutcome::accepted(reference)` carries an `OperationReference`. Merging outcomes preserves every reference in submission order:

- `OperationReference::RedfishTask` for standard Redfish `TaskService` tasks.
- `OperationReference::VendorJob` for vendor-specific job queues (such as Dell iDRAC lifecycle jobs).

State controllers poll Redfish tasks and vendor jobs through the `bmc-backend` status helpers. They can request cancellation for Redfish tasks when the BMC supports it.

With `bmc_backend = "drivers"`, `nico-api` resolves `ConsoleSpec` from the stored report without opening a Redfish connection. It returns the result in `BmcMetaDataGetResponse` for `ssh-console`. A missing report, missing service root, or unsupported console capability yields `ConsoleSpec::None` with a reason. Other selection errors fail the request.

## Related Documentation

- [Configuring BMC Drivers](../../configuration/bmc-drivers.md) — Site configuration for `bmc_backend`, `bmc_driver_rules`, and `nico-admin-cli site-explorer drivers`.
- [Adding Support for New Hardware](../../development/new_hardware_support.md) — Authoring drivers in `bmc-drivers` and validating real BMCs with `bmc-validate`.
- [Redfish Workflow](../redfish_workflow.md) — End-to-end BMC discovery, pairing, provisioning, and monitoring.
- [Redfish Endpoints Reference](endpoints_reference.md) — Redfish resources and response fields NICo reads and writes.
