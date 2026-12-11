# Adding Support for New Hardware

This guide explains how to qualify new BMC and server hardware against NVIDIA Infra Controller (NICo), implement capability drivers or quirks in the BMC Driver Platform (`crates/bmc-drivers/` over `nv-redfish`), and validate changes against a live BMC with `bmc-validate`.

Changes for new hardware must not break existing platforms. Guard deviations behind declarative identity matchers, capability drivers, or firmware quirks instead of changing a shared path for every BMC. Do not add new platform support to the deprecated `libredfish` library; refer to [Legacy `libredfish` Path (Deprecated)](#legacy-libredfish-path-deprecated) only when maintaining existing `libredfish` behavior.

For the crate architecture, capability table, and selection precedence, refer to [BMC Driver Platform](../architecture/redfish/bmc_driver_platform.md). For site-local driver overrides and enabling `bmc_backend = "drivers"`, refer to [BMC Drivers Configuration](../configuration/bmc-drivers.md). For end-to-end Redfish usage, refer to [Redfish Workflow](../architecture/redfish_workflow.md). For supported hardware, refer to the [Hardware Compatibility List](../hcl.md).

## Before You Start

Hardware support has a higher review bar than a software-only change because maintainers and CI might not have access to the device. Before writing code:

1. Open an issue through the [GitHub issue chooser](https://github.com/dsx-ai-factory/infra-controller/issues/new/choose) and agree on scope with the maintainers.

   Use a Feature/Enhancement request for a new vendor or platform, and a Bug Report for a regression on supported hardware. Include the NICo version, OEM, model or SKU, DPU generation, NICs, BMC firmware, reproduction steps, expected and observed behavior, affected Redfish endpoints, and any time limit on hardware access.

1. Check the [Hardware Compatibility List](../hcl.md) to avoid duplicating an already-supported platform or to determine whether this is a firmware regression on an existing one.

1. Confirm that the hardware exposes the operations NICo needs.

   For a managed host, this normally includes Redfish power control, boot-order management, UEFI Secure Boot configuration, firmware update, and Serial-over-LAN (SOL). Record any missing or OEM-only operation in the issue.

1. Capture evidence from the live BMC before designing a workaround.

   Run `bmc-explorer-cli` and read-only `bmc-validate` against the device, and collect service root, systems, managers, chassis, BIOS, boot options, network adapters, and firmware inventory payloads. Remove credentials, addresses, serial numbers, and other site-specific data before sharing captures.

The contributor is the hardware owner for the change and is responsible for validating it on the physical device. A build or mock-only test cannot establish that a vendor's real Redfish implementation works.

## Contribution Workflow and Pull Request Evidence

1. Complete issue scoping and evidence collection in [Before You Start](#before-you-start).

1. Follow [Upstream `nv-redfish` Changes](#upstream-nv-redfish-changes) if exploration, health monitoring, or typed driver calls require an upstream `nv-redfish` schema, OEM feature, or quirk.

1. Implement the driver, rule, or quirk changes for your situation in [The Three Scenarios](#the-three-scenarios), following [Driver Implementation Best Practices](#driver-implementation-best-practices), along with any required [Changes in NICo](#changes-in-nico) and [Optional BMC Mock Coverage](#optional-bmc-mock-coverage).

1. Complete live-BMC validation using [Testing Site Explorer with `bmc-explorer-cli`](#testing-site-explorer-with-bmc-explorer-cli) and [Validating Drivers Against a Live BMC with `bmc-validate`](#validating-drivers-against-a-live-bmc-with-bmc-validate).

1. Validate every affected lifecycle transition through a running NICo deployment with `bmc_backend = "drivers"` (if possible). A complete new host integration normally covers discovery and ingestion, inventory and health monitoring, BIOS and Secure Boot setup, boot order, power control, SOL, lockdown, credential rotation, instance creation and termination, reprovisioning, and affected firmware update paths. Refer to [Quick Start Guide](../getting-started/quick-start.md), [Ingesting Hosts](../provisioning/ingesting-hosts.md), [Managed Host State Diagrams](../architecture/state_machines/managedhost.md), [DPU Lifecycle Management](../dpu-management/dpu-lifecycle-management.md), and [Firmware Updates](../operations/firmware-updates.md).

1. Include the Hardware Compatibility List update in the same NICo pull request as the driver and exploration integration.

1. Open **one** NICo pull request using the repository [contribution process](https://github.com/dsx-ai-factory/infra-controller/blob/main/CONTRIBUTING.md) and [pull request template](https://github.com/dsx-ai-factory/infra-controller/blob/main/.github/PULL_REQUEST_TEMPLATE.md). Link the agreed issue and any upstream `nv-redfish` pull requests and releases, and ensure every commit is both DCO-signed-off and cryptographically signed.

Include the following evidence in the NICo pull request:

- Hardware OEM, model, and SKU
- BMC, BIOS, DPU, and NIC firmware versions that apply
- The `bmc-explorer-cli`, `bmc-validate`, and lifecycle paths tested, with results
- Any operation that could not be tested and why
- Any difference between the live Redfish surface and optional mock coverage

## The Three Scenarios

### Scenario 1: New BMC Vendor

The hardware uses a BMC firmware stack that does not match any existing rule in `crates/bmc-drivers/src/rules.rs`.

1. **Inspect what the standard drivers already handle.** Run read-only `bmc-validate` against the BMC first (refer to [Validating Drivers Against a Live BMC with `bmc-validate`](#validating-drivers-against-a-live-bmc-with-bmc-validate)). Only implement a vendor driver for capabilities where the BMC deviates from standard Redfish or for capabilities with no compiled standard driver (refer to [Capabilities](../architecture/redfish/bmc_driver_platform.md#capabilities)).

1. **Implement capability drivers** under `crates/bmc-drivers/src/<capability>/<vendor>/`. Implement the matching capability trait from `crates/bmc-platform/src/capabilities/` and follow [Driver Implementation Best Practices](#driver-implementation-best-practices).

1. **Register each driver in `drivers!`** in `crates/bmc-drivers/src/drivers.rs` using a unique kebab-case wire ID (`<vendor>-<family>-<capability>`). The macro generates the `Driver` variant, wire ID, capability mapping, and dispatch arm.

1. **Add a platform rule** in `crates/bmc-drivers/src/rules.rs` matching the vendor's `PlatformIdentity` fields (such as `Match::vendor(...)`, `Match::oem_key(...)`, or `Match::product(...)`). Select your vendor drivers with `.drivers([...])`, pin any intentionally standard capability with `.standard([...])`, and mark unsupported hardware features with `.unsupported([...])` so callers fail before issuing I/O.

1. **Add unit tests** in `crates/bmc-drivers/` covering rule selection, driver behavior, and status polling. `every_rule_names_compiled_drivers_of_the_right_capability` verifies catalogue integrity.

1. **Update `nv-redfish` and NICo exploration** if discovery, health monitoring, or typed driver calls need new schemas, OEM extensions, quirks, or a new `BMCVendor` / `HwType`. Refer to [Upstream `nv-redfish` Changes](#upstream-nv-redfish-changes) and [Changes in NICo](#changes-in-nico).

### Scenario 2: New Server Model with Quirks

The hardware uses an already-supported BMC vendor, but a specific model has different BIOS attributes, unusual boot-order behavior, unsupported capabilities, or OEM deviations.

1. **Capture the projected identity** with `bmc-validate --plan` (or `nico-admin-cli site-explorer drivers <BMC_IP>` on an explored BMC) to inspect the exact `system`, `manager`, `chassis`, and `firmware_inventory` values.

1. **Decide between a `Quirk`, a model rule, or a new capability driver:**
   - **Behavioral deviation within an existing driver:** Add a `Quirk` variant in `crates/bmc-platform/src/quirk.rs`, guard the branch inside the driver with `cx.has_quirk(Quirk::...)`, and attach the quirk in a model-scoped rule in `crates/bmc-drivers/src/rules.rs`. Quirks from all matching rules combine additively.
   - **Different capability selection (for example, marking `secure_boot` unsupported or selecting a different existing driver):** Add a narrower rule in `crates/bmc-drivers/src/rules.rs` matching `SystemModel`, `SystemSku`, `ChassisModel`, or `ManagerModel`. Precedence derives automatically from the most specific matched field (refer to [Precedence Order](../architecture/redfish/bmc_driver_platform.md#precedence-order)).
   - **Distinct capability workflow:** Implement a model-specific driver under `crates/bmc-drivers/src/<capability>/<vendor>/`, register it in `crates/bmc-drivers/src/drivers.rs`, and select it in a model rule in `crates/bmc-drivers/src/rules.rs`.

1. **Avoid rule ambiguity:** If two rules at the same precedence level can match the same BMC and select the same capability, ensure the narrower rule carries more matchers or uses a higher-precedence identity field so `Rules::resolve()` never hits `SelectionError::Ambiguous`.

### Scenario 3: New Firmware for an Existing Model

A firmware update on an already-supported model introduces regressions such as removed endpoints, changed schemas, renamed attributes, or version-specific bugs.

1. **Diff old and new Redfish payloads.** Query affected endpoints directly and run read-only `bmc-validate` with `RUST_LOG=warn` to see exact failing URLs and HTTP status codes:

   ```bash
   curl --insecure --user '<user>:<password>' https://<bmc-ip>/redfish/v1/<resource>
   ```

1. **Gate firmware-specific workarounds behind version matchers.** Add a `Quirk` in `crates/bmc-platform/src/quirk.rs` and bind it in `crates/bmc-drivers/src/rules.rs` using `Match::version_equal`, `Match::version_at_least`, `Match::version_below`, or `MatchPattern::FirmwareVersionRange` on `IdentityField::ManagerFirmware`, `IdentityField::SystemBiosVersion`, or `IdentityField::FirmwareInventory("<entry-id>")`.

1. **Handle schema and response differences defensively** in `nv-redfish` (for deserialization or CSDL mismatches) and in the capability driver (for missing optional properties or HTTP `404` responses).

1. **For urgent site workarounds before a NICo release**, operators can layer a site-local `[[bmc_driver_rules]]` override in site TOML. Refer to [BMC Drivers Configuration](../configuration/bmc-drivers.md#overriding-driver-selection-bmc_driver_rules).

## Driver Implementation Best Practices

Follow these conventions from `crates/bmc-drivers/` and `crates/bmc-platform/` when authoring or modifying capability drivers:

- **Delegate to `standard()` and override only deviations.** For capabilities with a compiled standard driver (refer to [Capabilities](../architecture/redfish/bmc_driver_platform.md#capabilities)), implement `fn standard(&self)` and override only the methods where the vendor deviates instead of duplicating standard Redfish logic.
- **Keep drivers stateless and put shared helpers in the right layer.** Model each driver as a unit struct (`pub(crate) struct ...;`) that receives transport, identity, and quirks through `OpCx`. Place pure no-I/O helpers beside their callers, cross-capability Redfish helpers on `resources::RedfishResourcesExt`, single-capability workflows on `Redfish<Capability>Ext` in `<capability>/support.rs`, and vendor-wide mechanics (such as job creation or staging) in `crates/bmc-drivers/src/<vendor>.rs`.
- **Use typed `nv-redfish` wrappers and advertised actions.** Navigate resources through `OpCx::service_root()`, `OpCx::system()`, `OpCx::manager()`, and `OpCx::action()` instead of raw `GET`/`POST`/`PATCH` calls or hardcoded URIs. If a standard or OEM schema, property, or action is missing, add typed support upstream in `nv-redfish` first (refer to [Upstream `nv-redfish` Changes](#upstream-nv-redfish-changes)).
- **Make writes idempotent and skip absent optional BIOS attributes.** Check current and pending values before writing (for example, `cx.unstaged_bios_attributes()`) and return `DriverOutcome::complete()` when nothing needs to change. Use `BiosAttribute` optional definitions unless an attribute is required on every target SKU so BMCs that reject unknown attributes do not fail the whole PATCH. Use `cx.fresh()` when a single operation must re-read a resource whose state or ETag changed after a write.
- **Declare `reserved_bios_attributes()`.** Every `bios`, `lockdown`, `console`, `boot_order`, or `power` driver that writes BIOS attributes must return those attribute names or patterns from `reserved_bios_attributes()` so user BIOS profiles do not overwrite driver-managed settings.
- **Return accurate `DriverOutcome` references and leave restarts to callers.** Return `DriverOutcome::complete()` for inline changes or `OperationReference::RedfishTask` / `OperationReference::VendorJob` for asynchronous work, combining composed writes with `.merge()`. Do not block inside a driver waiting for a host reboot—return the outcome and implement accurate status reads (`status()`, `lockdown`, `console`, `bios`, `boot_order`) so controllers and `bmc-validate` can poll and restart cleanly.
- **Preserve `PlatformError` contracts.**
  - Return `PlatformError::NotSent` only when preparation fails before any mutation is dispatched; never return `NotSent` after an earlier mutation in a composed operation has started.
  - Return `PlatformError::NotReady` when the BMC cannot yet answer for a supported resource (such as BIOS settings immediately after a BMC reset) so controllers retry instead of failing permanently.
  - Return `PlatformError::LockedDown` when lockdown blocks a write, and `PlatformError::Unsupported` when a sub-operation is unavailable on the platform.
- **Prefer `Quirk` flags over duplicating drivers.** Express model- or firmware-version deviations as `Quirk` variants in `crates/bmc-platform/src/quirk.rs` checked with `cx.has_quirk(...)` rather than cloning an entire driver. Never match `IdentityField::ManagerMacAddress` in compiled rules (`crates/bmc-drivers/src/rules.rs`); per-BMC targeting belongs in site `[[bmc_driver_rules]]`.

## Upstream `nv-redfish` Changes

[nv-redfish](https://github.com/NVIDIA/nv-redfish) is a separate upstream repository that powers Site Explorer reports, hardware health monitoring (`nico-hw-health`), and the BMC Driver Platform transport. Submit typed schema, OEM feature, or quirk changes upstream first and link those pull requests to your NICo hardware-support issue:

1. **Add missing typed resources, actions, or OEM extensions** in `nv-redfish` (gated behind Cargo features such as `oem-ami`, `oem-dell-attributes`, `oem-hpe`, `oem-lenovo`, `oem-nvidia`, and `oem-supermicro` in `nv-redfish/redfish/Cargo.toml`), then enable the feature in `crates/bmc-drivers/Cargo.toml` (and `crates/bmc-platform/Cargo.toml` if exposed in a capability trait).
1. **Add transport or schema quirks** in `nv-redfish/redfish/src/bmc_quirks.rs` when a firmware bug breaks discovery or deserialization: add a `Platform` variant, map it in `BmcQuirks::new()` from service-root vendor/version/product, and add quirk methods (such as `bug_missing_root_nav_properties()`, `expand_is_not_working_properly()`, `wrong_resource_status_state()`, or `fw_inventory_wrong_release_date()`).
1. **Update NICo after the upstream release.** Once the `nv-redfish` release is published, update `nv-redfish` in the workspace `Cargo.toml` and `Cargo.lock` in the same NICo pull request as your driver, exploration, test, and documentation changes.

<Warning title="No local paths">

Local path overrides (such as `nv-redfish = { path = "../nv-redfish/redfish" }`) are only for development before a release exists. Restore released dependency declarations and regenerate `Cargo.lock` before submitting the NICo pull request; do not commit local checkout paths.

</Warning>

## Changes in NICo

Beyond `crates/bmc-drivers/`, check whether the new hardware requires updates to NICo's vendor classification, exploration, or state controllers:

### `BMCVendor` Enum (`crates/bmc-vendor/src/lib.rs`)

NICo uses `BMCVendor` for vendor-level classification across exploration, credentials, and controllers. When adding a new vendor:

1. Add the variant to `BMCVendor` in `crates/bmc-vendor/src/lib.rs`.
1. Extend parsing in `From<&str>` and `from_udev_dmi()` as applicable.
1. If any legacy `libredfish` path still touches the vendor, update `bmc_vendor()` in `crates/redfish/src/libredfish/conv.rs`.

### `HwType` Enum (`crates/bmc-explorer/src/hw/mod.rs`)

The `bmc-explorer` crate classifies explored endpoints into `HwType` variants, each mapping to a `BMCVendor` through `bmc_vendor()`. For a new hardware type with distinct exploration behavior, add a variant to `HwType` and add a matching module under `crates/bmc-explorer/src/hw/`.

### State Controller Vendor Branches

Review `crates/machine-controller/src/handler.rs` and its submodules for `bmc_vendor().is_*()` checks. Prefer expressing hardware deviations through capability traits and `Quirk` flags in `crates/bmc-drivers/` rather than adding new vendor branches in the state controller.

## Testing Site Explorer with `bmc-explorer-cli`

Use the standalone BMC explorer tool to exercise the same `BmcEndpointExplorer` report-generation code as Site Explorer against a live BMC without requiring a running NICo deployment or database.

**The report writes as JSON to standard output (`stdout`)**, and diagnostic logs write to standard error (`stderr`). Validate that the report contains the expected systems, managers, chassis, network adapters, firmware inventory, boot interface, and vendor/model classification.

Build and run `bmc-explorer-cli` from the workspace root:

```bash
cargo build -p bmc-explorer-cli
cargo run -q -p bmc-explorer-cli -- \
  --username <bmc-user> \
  --password <bmc-password> \
  --boot-mac <host-boot-interface-mac> \
  --bmc-port 443 \
  <bmc-ip>
```

- `--boot-mac` is the MAC address of the interface from which the host boots (the host-facing `pf0` MAC of the primary DPU for managed-DPU hosts, or the selected primary NIC for zero-DPU hosts). Use the same MAC across exploration and `bmc-validate` boot-order checks. Omit it only when the platform does not require a selected boot interface. Refer to [Boot Interfaces and DPU Policies](../provisioning/boot-interfaces-and-dpu-modes.md).
- `--bmc-port` specifies the BMC HTTPS port (default `443`).
- `--benchmark <iterations>` repeats exploration and suppresses the JSON report for timing checks.

## Validating Drivers Against a Live BMC with `bmc-validate`

`bmc-validate` (`crates/bmc-driver-validator/`) is the standalone validation tool for the BMC Driver Platform. It discovers the target BMC, resolves drivers through the compiled rules in `bmc-drivers`, builds connections through `bmc-runtime` the same way NICo controllers do, and runs read, single-step apply, or full production-order lifecycle checks against real hardware.

Build the binary from the workspace root:

```bash
cargo build -p bmc-driver-validator
```

Run it with `cargo run -q -p bmc-driver-validator -- <args>` (or invoke the compiled `bmc-validate` binary directly from your Cargo target directory).

<Warning title="Mutating modes reboot hosts, rotate passwords, and can erase disks">

By default (without `--validate` or `--check`), `bmc-validate` only reads the BMC. The mutating modes change live hardware state:

- `--validate` replaces the factory password (using `--new-password`), runs account lifecycle tests, resets the BMC, modifies NTP/UTC, BIOS, boot order, serial console, UEFI password, and lockdown settings, and power-cycles the host or DPU.
- `--factory-reset-first` and `--end-state factory` lift lockdown, clear the UEFI password, reset BIOS to defaults, and factory-reset the BMC.
- `--allow-ac-cycle` cuts and restores AC power to the host.
- `--allow-storage-erase` wipes the boot storage controller's drives and recreates the boot volume.

Never run mutating modes against a production host or a machine carrying tenant data. Always preview the exact check list with `--plan` first.

</Warning>

### Passing Credentials Safely

Supply passwords through environment variables rather than command-line arguments so they do not appear in process listings:

| Environment Variable | Flag Equivalent | Purpose |
| --- | --- | --- |
| `BMC_PASSWORD` | `--password` | Account password; when `--new-password` is also set, this is the **factory** password |
| `BMC_NEW_PASSWORD` | `--new-password` | Replacement password applied when taking ownership (required by `--validate` and factory-reset checks) |
| `BMC_UEFI_PASSWORD` | `--uefi-password` | UEFI setup password to set during validation |
| `BMC_CURRENT_UEFI_PASSWORD` | `--current-uefi-password` | Existing UEFI setup password (default `""`; requires `--uefi-password`) |
| `BMC_HOST_PASSWORD` | `--host-password` | Host BMC password when validating a DPU with `--host-bmc` |

`bmc-validate` redacts all supplied passwords from its terminal output.

### Preview (`--plan`)

Use `--plan` to discover the BMC, print its projected `PlatformIdentity`, show the resolved `DriverMap` and active quirks, and list every check ID that would run—without executing any checks or changing passwords:

```bash
export BMC_PASSWORD='mypassword'
cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --boot-mac 00:11:22:33:44:55 \
  --plan \
  192.0.2.10
```

Add `--validate` and `BMC_NEW_PASSWORD` alongside `--plan` to preview the full production-order sequence without mutating the BMC.

### Read-Only Checks

Omitting `--validate` and `--check` runs every read check across all supported capabilities (up to `--jobs` in flight at once; default `4`). Capabilities resolved to `unsupported` or missing an optional flag (such as `--boot-mac` for `boot_order.status` or `--super-nics` for `super_nic.east_west`) are reported as unsupported or skipped rather than failing:

```bash
export BMC_PASSWORD='mypassword'
cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --boot-mac 00:11:22:33:44:55 \
  192.0.2.10
```

Narrow read checks to specific capabilities with `--only` (comma-separated or repeatable; cannot be combined with `--check` or `--validate`):

```bash
cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --only power,bios,lockdown \
  192.0.2.10
```

### Pinning Candidate Drivers (`--driver`)

Before writing a compiled rule in `crates/bmc-drivers/src/rules.rs`, pin one or more capabilities to a specific driver with repeatable `--driver` flags:

- Pass a compiled driver ID alone (its capability is inferred): `--driver dell-idrac-power`
- Pass `<capability>=<driver-id|standard|unsupported>`: `--driver power=standard --driver secure_boot=unsupported`

```bash
export BMC_PASSWORD='mypassword'
cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --driver power=standard \
  --driver ami-megarac-lockdown \
  192.0.2.10
```

### Targeted Checks (`--check`)

Run one or more specific checks by `<capability>.<name>` ID (comma-separated or repeatable; cannot be combined with `--only` or `--validate`), such as `power.state`, `bios.status`, or `boot_order.configure`. Each named check runs alone, without prerequisite steps from `--validate`. Run `--plan` (with or without `--validate`) to see the exact check IDs for a target BMC; passing an unknown check ID prints every known check ID and exits with code `2`:

```bash
export BMC_PASSWORD='mypassword'
cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --boot-mac 00:11:22:33:44:55 \
  --check power.state,bios.status,boot_order.status \
  192.0.2.10
```

### Full Lifecycle Validation (`--validate`)

`--validate` drives a test BMC from factory state through every capability its resolved selection supports, in the order NICo provisions hosts or DPUs (automatically choosing the DPU sequence when the `dpu` capability is supported, or the host sequence otherwise), followed by all read checks.

#### Host Validation Example

```bash
export BMC_PASSWORD='factory-password'
export BMC_NEW_PASSWORD='mynewpassword'
export BMC_UEFI_PASSWORD='myuefipassword'

cargo run -q -p bmc-driver-validator -- \
  --username admin \
  --validate \
  --end-state nico-ready \
  --boot-mac 00:11:22:33:44:55 \
  --ntp-server 192.0.2.1 \
  --verbose \
  192.0.2.10
```

#### DPU Validation Example

When validating a DPU BMC, supply `--host-bmc`, `--host-username`, and `BMC_HOST_PASSWORD` so `dpu.nic_mode` can power-cycle the host when testing NIC/DPU mode transitions. Optionally pass `--pk-pem` to also test Secure Boot platform key enrollment (when omitted, `secure_boot.enable` still enables Secure Boot without enrolling a key):

```bash
export BMC_PASSWORD='factory-password'
export BMC_NEW_PASSWORD='mynewpassword'
export BMC_HOST_PASSWORD='host-bmc-password'

cargo run -q -p bmc-driver-validator -- \
  --username root \
  --validate \
  --end-state nico-ready \
  --host-bmc 192.0.2.20 \
  --host-username admin \
  --pk-pem ./platform-key.pem \
  --verbose \
  192.0.2.10
```

#### Key `--validate` Options

| Option | Purpose |
| --- | --- |
| `--end-state <nico-ready\|factory>` | Final state after validation (`nico-ready` default: configured and locked down; `factory`: lifts lockdown, clears UEFI password if this run set it, resets BIOS, and factory-resets the BMC back to `BMC_PASSWORD`). Requires `--validate`. |
| `--factory-reset-first` | Before starting `--validate`, lifts lockdown, clears any existing UEFI password (when `--uefi-password` / `BMC_UEFI_PASSWORD` is supplied), resets BIOS, and factory-resets the BMC, then takes ownership again from `BMC_PASSWORD`. Useful for re-running `--validate` on a BMC left configured by an earlier run. Requires `--validate`. |
| `--port <PORT>` | BMC Redfish HTTPS port (default `443`). |
| `--bios-profile <PATH>` | Path to a JSON object of additional BIOS attributes to apply and verify on top of platform defaults. |
| `--ntp-server <SERVER>` | Repeatable NTP server address for `bmc_control.ntp`. |
| `--super-nics <COUNT>` | Number of ConnectX-9 SuperNICs expected on the host for `super_nic.*` checks. |
| `--allow-ac-cycle` | Permits `power.ac_cycle` (and `super_nic.east_west_in_effect`) to cut and restore host AC power. |
| `--allow-storage-erase` | Permits `storage.decommission_controller` and `storage.create_volume` to wipe the boot controller and recreate the boot volume. |

### Diagnostics and Exit Codes

- Pass `-v` / `--verbose` to stream each step of apply checks (driver calls, job/task polling, restarts, and status readbacks) to `stderr`.
- Set `RUST_LOG=warn` (or `RUST_LOG=debug`) to also log failed Redfish request URLs and HTTP status codes to `stderr`.

`bmc-validate` uses four exit codes:

| Exit Code | Meaning |
| --- | --- |
| `0` | All executed checks passed (or `--plan` succeeded). Unsupported and skipped checks do not fail a run. |
| `1` | One or more checks ended in `Fail`, `Unconfirmed`, or `Unreachable`. |
| `2` | Invalid arguments, input file error, driver-selection failure, or BMC connection/discovery error before checks completed. |
| `3` | A mutating check could not restore a temporary change (for example, host power state or DPU NIC mode). Inspect the unrestored summary before returning the machine to service. |

## Code Structure Reference

```text
crates/
├── bmc-platform/src/
│   ├── capabilities/         # 13 capability traits (Power, Bios, BootOrder, Lockdown, ...)
│   ├── identity.rs           # PlatformIdentity and resource identity structs
│   ├── matcher.rs            # IdentityField, MatchPattern, Precedence, derived_precedence()
│   ├── quirk.rs              # Quirk enum (additive model/firmware deviations)
│   └── operation.rs          # DriverOutcome, OperationReference (RedfishTask / VendorJob)
├── bmc-drivers/src/
│   ├── drivers.rs            # drivers! catalogue macro, Driver enum, SelectedDrivers
│   ├── rules.rs              # Compiled platform and quirk rules
│   ├── selection.rs          # Rule, Rules, ResolvedSelection, BLAKE3 SelectionHash
│   ├── resources.rs          # Shared Redfish resource helpers on OpCx
│   └── <capability>/         # Standard and vendor capability driver implementations
├── bmc-runtime/src/          # BmcRef, ConnectedBmc, DriverConnector, platform_identity()
├── bmc-backend/src/          # BmcConnector / BackendBmc migration router (drivers vs libredfish)
├── bmc-driver-validator/     # bmc-validate live-BMC validation binary
├── bmc-vendor/src/lib.rs     # BMCVendor enum + DMI/string parsing
├── bmc-explorer/src/hw/      # HwType enum and nv-redfish exploration logic
├── bmc-explorer-cli/         # Standalone live-BMC exploration tool
├── bmc-mock/src/hw/          # Simulated Redfish BMCs for CI regression tests
└── machine-controller/src/   # Machine state controller and platform_config
```

## Optional BMC Mock Coverage

A BMC mock is optional but strongly recommended for a new vendor or a platform with a distinct Redfish surface because it lets CI preserve discovery, inventory, driver selection, and provisioning behavior after access to the physical device ends.

To add one:

1. Add a platform module under `crates/bmc-mock/src/hw/`, following an existing platform such as `dell_poweredge_r750.rs` or `supermicro_gb300_nvl.rs`.
1. Register the module in `crates/bmc-mock/src/hw/mod.rs` and add a typed `HardwareType` variant in `crates/bmc-mock/src/lib.rs`.
1. Wire the variant through `crates/bmc-mock/src/machine_info.rs` so DPU count and type, vendor and product identity, Redfish version, manager, system, chassis, discovery, firmware inventory, and OEM behavior match the live BMC responses relevant to the test.
1. Add focused tests for the behavior the hardware contribution changes, such as driver selection, vendor detection, inventory, NIC-mode detection, or provisioning.

## Legacy `libredfish` Path (Deprecated)

<Warning title="Deprecated legacy path">

`libredfish` is deprecated and scheduled for removal once remaining operations finish migrating to `bmc-backend` and `bmc-drivers`. Use this section only when maintaining existing `libredfish` code or debugging an unmigrated operation on a site still running `bmc_backend = "libredfish"`. Do not add new hardware platforms to `libredfish`.

</Warning>

### Legacy `libredfish` Structure

In the legacy [libredfish](https://github.com/NVIDIA/libredfish) repository:

- `libredfish/src/model/service_root.rs` defines `RedfishVendor` and `ServiceRoot::vendor()` detection.
- `libredfish/src/standard.rs` defines `RedfishStandard` and dispatches vendor implementations in `set_vendor`.
- `libredfish/src/<vendor>.rs` implements the monolithic `Redfish` trait per vendor (`machine_setup`, `lockdown`, `set_boot_order_dpu_first`, `setup_serial_console`, `change_password`, and polling methods).
- `crates/redfish/src/libredfish/conv.rs` maps `RedfishVendor` to NICo's `BMCVendor` enum.

### Debugging Legacy `libredfish` Operations with `nico-admin-cli redfish`

To exercise a legacy `libredfish` operation directly against a BMC (for example, when comparing behavior against `bmc-validate`):

```bash
cargo build -p nico-admin-cli

# Example direct Redfish calls through nico-admin-cli (legacy libredfish client)
cargo run -q -p nico-admin-cli -- redfish \
  --address 192.0.2.10 \
  --username admin \
  --password mypassword \
  get-power-state

cargo run -q -p nico-admin-cli -- redfish \
  --address 192.0.2.10 \
  --username admin \
  --password mypassword \
  bios-attrs
```

To test against a local checkout of `libredfish`, override `libredfish = { path = "libredfish" }` in the workspace `Cargo.toml` before building `nico-admin-cli`, and revert the override before committing.
