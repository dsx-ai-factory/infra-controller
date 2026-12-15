# Adding Support for New Hardware

This guide explains how to qualify new BMC and server hardware against NVIDIA Infra Controller (NICo), implement capability drivers, rules, or quirks in the BMC Driver Platform (`crates/bmc-drivers/` over `nv-redfish`), and qualify standalone drivers against a live BMC with `bmc-validate`.

Changes for new hardware must not break existing platforms. Guard deviations behind declarative identity matchers, capability drivers, or firmware quirks instead of changing a shared path for every BMC. Do not add new platform support to the deprecated `libredfish` library; refer to [Legacy `libredfish` Path (Deprecated)](#legacy-libredfish-path-deprecated) only when maintaining existing `libredfish` behavior.

For the full crate architecture and capability table, refer to [BMC Driver Platform](../architecture/redfish/bmc_driver_platform.md). For site-local TOML overrides (`[[bmc_driver_rules]]`) and enabling `bmc_backend = "drivers"`, refer to [Configuring BMC Drivers](../configuration/bmc-drivers.md). For end-to-end Redfish usage, refer to [Redfish Workflow](../architecture/redfish_workflow.md). For supported hardware, refer to the [Hardware Compatibility List](../hcl.md).

## How the Driver Platform Works

If you are new to NICo's BMC drivers, start with this mental model:

1. **Identity:** NICo projects a BMC's Redfish service root, primary `ComputerSystem`, `Manager`, `Chassis`, and non-drive `FirmwareInventory` into a structured `PlatformIdentity`.
1. **Selection:** Compiled rules in `crates/bmc-drivers/src/rules.rs` match fields of that `PlatformIdentity` to pick one driver for each of the 13 independent capabilities (such as `power`, `bios`, `boot_order`, `lockdown`, `accounts`, and `console`) plus any additive `Quirk` flags. Eight capabilities default to a compiled `standard` Redfish driver when no rule matches; five (`lockdown`, `storage`, `dpu`, `console`, and `super_nic`) have no standard Redfish form and default to `unsupported` until a rule selects a driver. Refer to [Capabilities](../architecture/redfish/bmc_driver_platform.md#capabilities).
1. **Qualification:** `bmc-validate --validate` runs a host or DPU setup sequence in production order through `bmc-runtime`, followed by read checks. Review `Skipped` and `Unsupported` results even on exit `0`, then test operations outside the validator (such as firmware flashing and host Secure Boot disablement) in a NICo deployment before qualifying the hardware for ingestion.

## Before You Start

Hardware support has a higher review bar than a software-only change because maintainers and CI might not have access to the device. Before writing code:

1. Check the [Hardware Compatibility List](../hcl.md) and [existing issues](https://github.com/dsx-ai-factory/infra-controller/issues) to determine whether the platform needs new support or a regression fix.

1. Open an issue using the appropriate GitHub form and agree on scope with the maintainers:

   - [Hardware Support / Onboarding](https://github.com/dsx-ai-factory/infra-controller/issues/new?template=hardware_onboarding.yml) for a new vendor, model, or untested platform.
   - [Bug Report](https://github.com/dsx-ai-factory/infra-controller/issues/new?template=bug_report_form.yml) for a regression on supported hardware (include the last working NICo and firmware versions).

   Include the NICo version, OEM, model or SKU, DPU generation, NICs, exact BIOS and BMC firmware versions, and any time limit on hardware access. For failures, include reproduction steps, expected and observed behavior, and affected Redfish endpoints.

1. Confirm that the hardware exposes the operations NICo needs.

   For a managed host, this normally includes Redfish power control, boot-order management, UEFI Secure Boot configuration, firmware update, and Serial-over-LAN (SOL). Drivers that restart or reset over IPMI also require direct IPMI connectivity and `/usr/bin/ipmitool` on the machine running `bmc-validate`. Record any missing or OEM-only operation in the issue.

1. Capture baseline evidence from the live BMC before designing a workaround.

   Run `bmc-explorer-cli` and `bmc-validate --plan` against the device, and collect any failing Redfish payloads. Remove credentials, session tokens, addresses, serial numbers, and other site-specific data before sharing captures.

The contributor is the hardware owner for the change and is responsible for validating it on the physical device. A build or mock-only test cannot establish that a vendor's real Redfish implementation works.

## Validating Drivers Against a Live BMC with `bmc-validate`

`bmc-validate` (`crates/bmc-driver-validator/`) is the standalone qualification tool for the BMC Driver Platform. It connects directly to the BMC using the compiled rules in `bmc-drivers` and `bmc-runtime` (it does not read a site's stored exploration report, credential store, `nico-bmc-proxy`, or `bmc_driver_rules`).

Build the binary from the workspace root:

```bash
cargo build -p bmc-driver-validator
```

Run it with `cargo run -q -p bmc-driver-validator -- <args>` (or invoke the compiled `bmc-validate` binary directly from your Cargo target directory).

<Warning title="Mutating modes reboot hosts, rotate passwords, and can erase disks">

Without `--validate`, `--check`, or `--new-password` / `BMC_NEW_PASSWORD`, `bmc-validate` only reads the BMC. The mutating options change live hardware state:

- `--new-password` / `BMC_NEW_PASSWORD` triggers ownership takeover and replaces the BMC password **before discovery**, even without `--validate` or `--check` (only `--plan` skips password replacement). Always `unset BMC_NEW_PASSWORD` before running read-only checks.
- `--validate` replaces the factory password (using `--new-password`), runs account lifecycle tests, resets the BMC, modifies NTP/UTC, BIOS, boot order, serial console, UEFI password, and lockdown settings, and power-cycles the host or DPU.
- `--validate` picks the DPU sequence only when the `dpu` capability resolves to a driver; an unrecognized DPU receives the host sequence. **Check `--plan` first and stop if the planned sequence does not match the device.**
- `--factory-reset-first` and `--end-state factory` lift lockdown, clear the UEFI password, reset BIOS to defaults, and factory-reset the BMC.
- `--allow-ac-cycle` cuts and restores AC power to the host.
- `--allow-storage-erase` wipes the boot storage controller's drives and recreates the boot volume.

Never run mutating modes against a production host or a machine carrying tenant data.

</Warning>

### Full Lifecycle Validation

**Use `--validate` with the default `--end-state nico-ready` to qualify the standalone drivers.** The validator runs a host or DPU setup sequence in production order, followed by read checks. Review `Skipped` and `Unsupported` results even when the run exits `0`, and confirm that every required check ran. Test affected operations outside the validator, such as firmware flashing and host Secure Boot disablement, in a NICo deployment before qualifying the hardware for ingestion.

Pass credentials through environment variables (`BMC_PASSWORD` for the current or factory password, `BMC_NEW_PASSWORD` for the replacement password, `BMC_UEFI_PASSWORD` / `BMC_CURRENT_UEFI_PASSWORD` for UEFI setup passwords, and `BMC_HOST_PASSWORD` for DPU host BMCs) to keep credentials out of command arguments; `bmc-validate` redacts supplied passwords from its output. Running inside parentheses `( ... )` keeps exported credentials scoped to a subshell.

#### Host Validation

Run `--plan` first and verify the driver map and planned steps. Planning requires credentials that can read BMC inventory. If a factory BMC blocks inventory reads until the password changes, use an isolated test BMC with credentials that already permit discovery. Run validation without `--plan` only after the plan confirms the expected drivers and steps:

```bash
(
  set -e
  unset BMC_HOST_PASSWORD BMC_CURRENT_UEFI_PASSWORD
  read -rs -p 'Factory BMC password: ' BMC_PASSWORD
  printf '\n'
  read -rs -p 'New BMC password: ' BMC_NEW_PASSWORD
  printf '\n'
  if [[ -z "$BMC_NEW_PASSWORD" ]]; then
    printf 'The new BMC password must not be empty.\n' >&2
    exit 1
  fi
  read -rs -p 'UEFI setup password: ' BMC_UEFI_PASSWORD
  printf '\n'
  export BMC_PASSWORD BMC_NEW_PASSWORD BMC_UEFI_PASSWORD

  cargo run -q -p bmc-driver-validator -- \
    --username admin \
    --validate \
    --plan \
    --end-state nico-ready \
    --boot-mac 00:11:22:33:44:55 \
    --ntp-server 192.0.2.1 \
    --verbose \
    192.0.2.10
)
```

#### DPU Validation

When validating a DPU BMC, supply `--host-bmc`, `--host-username`, and `BMC_HOST_PASSWORD` so `dpu.nic_mode` can power-cycle the host on each NIC/DPU mode transition. Run `--plan` first and verify the driver map and planned steps (planning requires credentials that can read BMC inventory; if a factory BMC blocks inventory reads until the password changes, use an isolated test BMC with credentials that already permit discovery). Run validation without `--plan` only after the plan confirms the expected drivers and steps:

```bash
(
  set -e
  unset BMC_UEFI_PASSWORD BMC_CURRENT_UEFI_PASSWORD
  read -rs -p 'Factory DPU BMC password: ' BMC_PASSWORD
  printf '\n'
  read -rs -p 'New DPU BMC password: ' BMC_NEW_PASSWORD
  printf '\n'
  if [[ -z "$BMC_NEW_PASSWORD" ]]; then
    printf 'The new DPU BMC password must not be empty.\n' >&2
    exit 1
  fi
  read -rs -p 'Host BMC password: ' BMC_HOST_PASSWORD
  printf '\n'
  export BMC_PASSWORD BMC_NEW_PASSWORD BMC_HOST_PASSWORD

  cargo run -q -p bmc-driver-validator -- \
    --username root \
    --validate \
    --plan \
    --end-state nico-ready \
    --host-bmc 192.0.2.20 \
    --host-username admin \
    --verbose \
    192.0.2.10
)
```

To also test Secure Boot platform key enrollment on a DPU, add `--pk-pem /path/to/platform-key.pem` to the command above. When `--pk-pem` is omitted, `secure_boot.enable` still enables Secure Boot without enrolling a key.

#### Key Validation Options

| Option                              | Purpose                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ----------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--end-state <nico-ready\|factory>` | Final state after validation (`nico-ready` default: configured and locked down; `factory`: lifts lockdown, clears UEFI password if this run's change passed or returned `Unconfirmed`, resets BIOS, and factory-resets the BMC back to `BMC_PASSWORD`). Requires `--validate`.                                                                                                                                                                                      |
| `--factory-reset-first`             | Before `--validate`, lifts lockdown, clears the UEFI password when supplied, resets BIOS, and factory-resets the BMC. For a BMC left configured by an earlier run, set `BMC_PASSWORD` to the factory password and `BMC_NEW_PASSWORD` to the replacement password already active on the BMC. If the earlier run set a UEFI password, pass it as `BMC_UEFI_PASSWORD` or `--uefi-password` to clear it. If omitted, the clear step skips and the BIOS reset can leave the host at a password prompt. Requires `--validate`. |
| `--boot-mac <MAC>`                  | MAC address of the host interface boot order should put first (required for boot-order checks).                                                                                                                                                                                                                                                                                                                                                                        |
| `--port <PORT>`                     | BMC Redfish HTTPS port (default `443`).                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `--bios-profile <PATH>`             | Path to a JSON object of additional BIOS attributes to apply and verify on top of platform defaults.                                                                                                                                                                                                                                                                                                                                                                   |
| `--ntp-server <SERVER>`             | Repeatable NTP server address for `bmc_control.ntp`.                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `--super-nics <COUNT>`              | Number of ConnectX-9 SuperNICs expected on the host for `super_nic.*` checks (`super_nic.enable_east_west` can apply changes without `--allow-ac-cycle`).                                                                                                                                                                                                                                                                                                              |
| `--host-bmc <HOST_BMC>`             | Host BMC address for DPU NIC-mode power cycles as `IP`, `IP:PORT`, or `[IPv6]:PORT` when an IPv6 address includes a port (requires `--host-username` and `--host-password` / `BMC_HOST_PASSWORD`; port defaults to `443`).                                                                                                                                                                                                                                             |
| `--pk-pem <PATH>`                   | Optional PEM file of the platform key for Secure Boot enrollment on a DPU.                                                                                                                                                                                                                                                                                                                                                                                             |
| `--allow-ac-cycle`                  | Permits `power.ac_cycle` to cut and restore host AC power (and lets `super_nic.east_west_in_effect` poll after the cycle).                                                                                                                                                                                                                                                                                                                                             |
| `--allow-storage-erase`             | Permits `storage.decommission_controller` and `storage.create_volume` to wipe the boot controller and recreate the boot volume (skipped if no boot controller or zero drives are reported).                                                                                                                                                                                                                                                                            |

### Iterative Debugging Modes

While developing drivers or isolating a failure before re-running `--validate`, `bmc-validate` provides targeted helper modes. Prompt for `BMC_PASSWORD` (verifying that `read` succeeded) and ensure `BMC_NEW_PASSWORD` is unset before read-only runs:

```bash
unset BMC_NEW_PASSWORD
if read -rs -p 'BMC password: ' BMC_PASSWORD; then
  printf '\n'
  export BMC_PASSWORD
else
  printf 'Failed to read BMC password.\n' >&2
fi
```

- **Preview plan (`--plan`):** Discovers the BMC, prints its projected `service_root`, `system`, `manager`, and `chassis` identity, resolved `DriverMap`, active quirks, and planned check IDs without executing checks or changing passwords. Planning requires credentials that can read BMC inventory; if a factory BMC blocks inventory reads until the password changes, use an isolated test BMC with credentials that already permit discovery. To inspect manager MAC addresses (which `--plan` omits), check the `identity` output of `nico-admin-cli site-explorer drivers <BMC_IP>`.

  ```bash
  cargo run -q -p bmc-driver-validator -- \
    --username admin --boot-mac 00:11:22:33:44:55 --plan 192.0.2.10
  ```

- **Read-only checks (default / `--only`):** Omitting `--validate`, `--check`, and `--new-password` / `BMC_NEW_PASSWORD` runs all read checks across supported capabilities (up to `--jobs`, default `4`). Narrow to specific capabilities with `--only` (comma-separated or repeatable; conflicts with `--check` and `--validate`):

  ```bash
  cargo run -q -p bmc-driver-validator -- \
    --username admin --only power,bios,lockdown 192.0.2.10
  ```

- **Pin candidate drivers (`--driver`):** Test an existing driver, `standard`, or `unsupported` before adding a compiled rule in `crates/bmc-drivers/src/rules.rs` (repeatable as `<driver-id>` or `<capability>=<driver-id|standard|unsupported>`, pinning each capability at most once):

  ```bash
  cargo run -q -p bmc-driver-validator -- \
    --username admin --driver power=standard --driver ami-megarac-lockdown 192.0.2.10
  ```

- **Targeted checks (`--check`):** Run one or more checks alone by `<capability>.<name>` ID (comma-separated or repeatable; conflicts with `--only` and `--validate`), without prerequisite steps from `--validate`. **Some checks mutate hardware**—preview with `--plan` first. An unknown ID prints all known IDs and exits `2`:

  ```bash
  cargo run -q -p bmc-driver-validator -- \
    --username admin --boot-mac 00:11:22:33:44:55 \
    --check power.state,bios.status,boot_order.status 192.0.2.10
  ```

### Diagnostics and Exit Codes

- Pass `-v` / `--verbose` to stream each step of apply checks (driver calls, job/task polling, restarts, and status readbacks) to `stderr`.
- Set `RUST_LOG=warn` (or `RUST_LOG=debug`) to also log failed Redfish request URLs and HTTP status codes to `stderr`.

| Exit Code | Meaning                                                                                                                                                                                |
| --------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `0`       | All executed checks passed (or `--plan` succeeded) with no unrestored changes. Review `Skipped` and `Unsupported` lines before accepting readiness.                                    |
| `1`       | One or more checks ended in `Fail`, `Unconfirmed`, or `Unreachable`.                                                                                                                   |
| `2`       | Invalid arguments, input file error, ownership failure, discovery/selection failure, or connection error. If `BMC_NEW_PASSWORD` or `--factory-reset-first` was set, verify the BMC's current password before retrying. |
| `3`       | A mutating check could not confirm restoration (takes precedence over `1`). Inspect the unrestored summary and verify power, NIC mode, and settings before returning the machine to service. |

## Implementing Drivers, Rules, and Quirks

### Step 1: Inspect Identity and Baseline Failures

Start with `bmc-validate --plan` and read-only checks with `RUST_LOG=warn` to see which drivers NICo already selects and where the BMC deviates:

- To inspect `firmware_inventory` entries or manager MAC addresses (which `--plan` omits), check `nico-admin-cli site-explorer drivers <BMC_IP>` (default, JSON, or YAML; CSV omits identity fields) or the non-drive `FirmwareInventory` entries in `bmc-explorer-cli` output (`bmc-validate --only firmware` shows raw driver inventory, which can differ from normalized exploration versions).
- To inspect raw Redfish responses for a failing endpoint (`curl` prompts for the password when you omit it after `--user`):

  ```bash
  curl --insecure --user admin 'https://192.0.2.10/redfish/v1/Systems'
  ```

### Step 2: Choose the Narrowest Extension Point

Prefer the smallest change that isolates your hardware's deviation:

1. **Add a `Quirk`** when an existing driver works except for a model- or firmware-specific behavior. Add a variant to `Quirk` in `crates/bmc-platform/src/quirk.rs`, guard the branch inside the driver with `cx.has_quirk(Quirk::...)`, and attach it in `crates/bmc-drivers/src/rules.rs`. Quirks from every matching rule combine additively.
1. **Add a selection `Rule`** in `crates/bmc-drivers/src/rules.rs` when existing drivers already cover the hardware, or when a model needs to pin a capability to `.standard([...])` or mark it `.unsupported([...])`. (Test candidate combinations first with `bmc-validate --driver ...`.)
1. **Add a new capability driver** when a vendor or model needs a distinct Redfish workflow, or for any capability without a compiled standard driver (`lockdown`, `storage`, `dpu`, `console`, `super_nic`):
   - Create `crates/bmc-drivers/src/<capability>/<vendor>/<family>.rs` implementing the capability trait from `crates/bmc-platform/src/capabilities/`, and expose the module from `crates/bmc-drivers/src/<capability>/mod.rs` (`pub(crate) mod <vendor>;`) and `<vendor>/mod.rs` (`pub(crate) mod <family>;`).
   - Register the driver in `drivers!` in `crates/bmc-drivers/src/drivers.rs` with a unique kebab-case wire ID (`<vendor>-<family>-<capability>`).
   - Select the driver in a rule in `crates/bmc-drivers/src/rules.rs`.

For urgent site workarounds before a NICo release, operators can layer a site-local `[[bmc_driver_rules]]` override in site TOML. Refer to [Configuring BMC Drivers](../configuration/bmc-drivers.md#overriding-driver-selection).

### Compiled Rule Matchers and Precedence

Rules in `crates/bmc-drivers/src/rules.rs` do not declare manual priority numbers. `derived_precedence()` computes a rule's tier from the most specific `IdentityField` in its matchers:

| Rank (lowest to highest) | Precedence Tier       | `IdentityField` Values Producing This Tier                                                                                  |
| ------------------------ | --------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| 1                        | `StandardDefault`     | Empty matcher list (catch-all) or only version matchers                                                                     |
| 2                        | `VendorManufacturer`  | `ServiceRootVendor`, `ServiceRootOemKey`, `SystemManufacturer`, `ChassisManufacturer`                                       |
| 3                        | `BmcProductManager`   | `ServiceRootProduct`, `ManagerModel`                                                                                        |
| 4                        | `ExactSystemIdentity` | `SystemId`, `ManagerId`, `SystemModel`, `SystemSku`, `SystemPartNumber`, `ChassisId`, `ChassisModel`, `ChassisPartNumber`   |

- **Version matchers (`ManagerFirmware`, `SystemBiosVersion`, `FirmwareInventory(id)`)** do not raise a rule's precedence tier on their own, but they add to its matcher count. Version comparisons use `version-compare` (not SemVer).
- **Tie-breaking:** For each capability independently, the highest precedence tier wins; within the same tier, the rule with the most matchers wins. Two matching rules tied on both tier and matcher count for the same capability fail selection with `SelectionError::Ambiguous`, so ensure narrower rules either match a higher-tier field or carry more matchers.
- **No MAC matchers in compiled rules:** `Rules::new()` rejects `IdentityField::ManagerMacAddress` in compiled rules; per-BMC overrides belong in site `[[bmc_driver_rules]]` (which always outrank all four compiled tiers).
- **Helper constructors on `IdentityMatcher` (`Match` in `rules.rs`):** `Match::vendor(...)`, `Match::oem_key(...)`, `Match::product(&[...])`, `Match::chassis_manufacturer(...)`, `Match::exact(field, ...)`, `Match::contains(field, ...)`, `Match::contains_any_case(field, ...)`, `Match::version_equal(field, ...)`, `Match::version_at_least(field, ...)`, `Match::version_below(field, ...)`, or `Match::new(field, MatchPattern::...)` for `Prefix`, `OneOf`, and `FirmwareVersionRange`.

#### Example: Driver, Catalogue Registration, and Rule

A minimal capability driver implements `fn standard(&self)` and overrides only the vendor's deviations (adapted from `crates/bmc-drivers/src/power/hpe/ilo.rs`):

```rust
// crates/bmc-drivers/src/power/acme/bmc.rs
use async_trait::async_trait;
use bmc_platform::{DriverOutcome, OpCx, PlatformError, Power};
use nv_redfish::core::{ActionError, Bmc};
use nv_redfish::resource::ResetType;

use crate::power::standard::StandardPower;

pub(crate) struct AcmePower;

#[async_trait]
impl<B: Bmc> Power<B> for AcmePower
where
    B::Error: ActionError,
{
    fn standard(&self) -> &dyn Power<B> {
        &StandardPower
    }

    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        reset_type: ResetType,
    ) -> Result<DriverOutcome, PlatformError> {
        match reset_type {
            ResetType::ForceRestart => self.standard().set(cx, ResetType::GracefulRestart).await,
            other => self.standard().set(cx, other).await,
        }
    }
}
```

Expose `acme` in `crates/bmc-drivers/src/power/mod.rs` and `bmc` in `crates/bmc-drivers/src/power/acme/mod.rs`, then register the driver in `drivers!` (`crates/bmc-drivers/src/drivers.rs`):

```rust
    Power as power, with_power: Power = power::standard::StandardPower {
        AcmeBmcPower = "acme-bmc-power" => power::acme::bmc::AcmePower,
        // ...
    }
```

Add a compiled rule (and any model/firmware quirk rule) in `built_ins()` in `crates/bmc-drivers/src/rules.rs`:

```rust
    rules.push(
        Rule::new("acme", [Match::vendor("Acme")])
            .drivers([AcmeBmcPower])
            .unsupported([Capability::SecureBoot]),
    );

    rules.push(
        Rule::new(
            "acme-x100-firmware-quirk",
            [
                Match::vendor("Acme"),
                Match::exact(IdentityField::SystemModel, "X100"),
                Match::version_below(IdentityField::ManagerFirmware, "2.1.0"),
            ],
        )
        .quirks([Quirk::RedfishRestartCutsDpuPower]),
    );
```

### Step 3: Unit-Test and Re-Qualify to `nico-ready`

1. Add unit tests in `crates/bmc-drivers/` covering both sides of every rule boundary, driver behavior, and status polling, then run:

   ```bash
   cargo test -p bmc-drivers
   ```

   `every_rule_names_compiled_drivers_of_the_right_capability` verifies catalogue integrity across all built-in rules.
1. Re-run `bmc-validate --validate` against the physical BMC **without** `--driver` pins (pass `--factory-reset-first` if an earlier run left the BMC configured) until the run passes to `nico-ready` with exit code `0`.

### Driver Implementation Best Practices

Follow these conventions from `crates/bmc-drivers/` and `crates/bmc-platform/` when authoring or modifying capability drivers:

- **Delegate to `standard()` and override only deviations.** For capabilities with a compiled standard driver (refer to [Capabilities](../architecture/redfish/bmc_driver_platform.md#capabilities)), implement `fn standard(&self)` and override only the methods where the vendor deviates instead of duplicating standard Redfish logic.
- **Keep drivers stateless and put shared helpers in the right layer.** Model each driver as a unit struct (`pub(crate) struct ...;`) that receives transport, identity, and quirks through `OpCx`. Place pure no-I/O helpers beside their callers, cross-capability Redfish helpers on `resources::RedfishResourcesExt`, single-capability workflows on `Redfish<Capability>Ext` in `<capability>/support.rs`, and vendor-wide mechanics (such as job creation or staging) in `crates/bmc-drivers/src/<vendor>.rs`.
- **Use typed `nv-redfish` wrappers and advertised actions.** Navigate resources through `OpCx::service_root()`, `OpCx::system()`, `OpCx::manager()`, and `OpCx::action()` instead of raw `GET`/`POST`/`PATCH` calls or hardcoded URIs. Isolate any firmware-specific URI workaround when firmware refuses discovery reads. If a standard or OEM schema, property, or action is missing, add typed support upstream in `nv-redfish` first (refer to [Upstream Redfish Library Changes](#upstream-redfish-library-changes)).
- **Make writes idempotent and skip absent optional BIOS attributes.** Check current and pending values before writing (for example, `cx.unstaged_bios_attributes(&attributes)`) and return `DriverOutcome::complete()` when nothing needs to change. Use `BiosAttribute` optional definitions unless an attribute is required on every target SKU so BMCs that reject unknown attributes do not fail the whole PATCH. Use `cx.fresh()` when a single operation must re-read a resource whose state or ETag changed after a write.
- **Declare `reserved_bios_attributes()`.** Every `bios`, `lockdown`, `console`, `boot_order`, or `power` driver that writes BIOS attributes must return those attribute names or patterns from `reserved_bios_attributes()` so user BIOS profiles do not overwrite driver-managed settings.
- **Return accurate `DriverOutcome` references and leave restarts to callers.** Return `DriverOutcome::complete()` for inline changes or `DriverOutcome::accepted(reference)` wrapping an `OperationReference` (`RedfishTask` or `VendorJob`) for asynchronous work, combining composed writes with `.merge()`. Do not block inside a driver waiting for a host reboot—return the outcome and implement accurate status reads (`status()`, `lockdown`, `console`, `bios`, `boot_order`) so controllers and `bmc-validate` can poll and restart cleanly.
- **Preserve `PlatformError` contracts.**
  - Return `PlatformError::NotSent` only when preparation fails before any mutation is dispatched; never return `NotSent` after an earlier mutation in a composed operation has started.
  - Return `PlatformError::NotReady` when the BMC cannot yet answer for a supported resource (such as BIOS settings immediately after a BMC reset) so controllers retry instead of failing permanently.
  - Return `PlatformError::LockedDown` when lockdown blocks a write, and `PlatformError::Unsupported` when a sub-operation is unavailable on the platform.
- **Prefer `Quirk` flags over duplicating drivers.** Express model- or firmware-version deviations as `Quirk` variants in `crates/bmc-platform/src/quirk.rs` checked with `cx.has_quirk(...)` rather than cloning an entire driver.

## Upstream Redfish Library Changes

[nv-redfish](https://github.com/dsx-ai-factory/nv-redfish) is a separate upstream repository that powers Site Explorer reports, hardware health monitoring (`nico-hw-health`), and the BMC Driver Platform transport. Submit typed schema, OEM feature, or quirk changes upstream first and link those pull requests to your NICo hardware-support issue:

1. **Add missing typed resources, actions, or OEM extensions** in `nv-redfish` (gated behind Cargo features such as `oem-ami`, `oem-dell-attributes`, `oem-hpe`, `oem-lenovo`, `oem-nvidia`, and `oem-supermicro` in `nv-redfish/redfish/Cargo.toml`), then enable the feature in `crates/bmc-drivers/Cargo.toml` (and `crates/bmc-platform/Cargo.toml` if exposed in a capability trait).
1. **Add malformed-document quirks** in the upstream `nv-redfish-quirks` crate (`BmcQuirks::classify()` matches `RootEvidence` against rules in `quirks/src/platform.rs`, with repairs registered in `quirks/src/rules.rs`) and test both affected and unaffected responses.
1. **Update NICo after the upstream release.** Once upstream publishes the `nv-redfish` release, update `nv-redfish` in the workspace `Cargo.toml` and `Cargo.lock`. If combining the dependency update (`Cargo.toml` / `Cargo.lock`, which counts toward the CI and build toolchain domain) with driver and controller changes would exceed two review domains, land the dependency update in a standalone or stacked pull request first.

<Warning title="No local paths">

Local path overrides (such as `nv-redfish = { path = "../nv-redfish/redfish" }`) are only for development before a release exists. Restore released dependency declarations and regenerate `Cargo.lock` before submitting the NICo pull request; do not commit local checkout paths.

</Warning>

### Getting Redfish Library Fixes into NICo

If a BIOS or BMC firmware update breaks a working platform, check whether a newer `nv-redfish` or `libredfish` release already fixes the issue before writing a new driver. For example, [issue #10113](https://github.com/dsx-ai-factory/infra-controller/issues/10113) describes a Supermicro B300 BIOS setup HTTP `405` failure in NICo `v2.1.0` (`libredfish` `v0.47.5`) that [upstream PR #146](https://github.com/dsx-ai-factory/libredfish/pull/146) fixed in `v0.47.8`.

Check the deployed NICo tag's `Cargo.toml` and `Cargo.lock` for the exact `libredfish` Git tag and `nv-redfish` crate versions, and include them in your bug report along with the failing request, sanitized response, and upstream fix link. Update dependencies on `main` first. For supported release tiers, refer to [Fix Backporting](../../RELEASE.md#fix-backporting) (EOL releases receive no backports). If your site builds NICo from a fork with an updated library, your site owns regression testing and support for that build.

## Exploration and Other Changes in NICo

Beyond `crates/bmc-drivers/`, check whether the new hardware requires exploration, vendor-classification, or mock updates:

### Vendor Classification, Hardware Types, and State Controllers

- **`BMCVendor` (`crates/bmc-vendor/src/lib.rs`):** For a new vendor, add a variant to `BMCVendor` and extend `From<&str>` and `from_udev_dmi()` as applicable (and `bmc_vendor()` in `crates/redfish/src/libredfish/conv.rs` if any legacy `libredfish` path still touches it).
- **`HwType` (`crates/bmc-explorer/src/hw/mod.rs`):** For a hardware type with distinct exploration behavior, add a `HwType` variant mapping to `BMCVendor` through `bmc_vendor()` and add a matching module under `crates/bmc-explorer/src/hw/`.
- **State controllers (`crates/machine-controller/src/handler.rs`):** Prefer expressing hardware deviations through capability traits and `Quirk` flags in `crates/bmc-drivers/` rather than adding new `bmc_vendor().is_*()` branches in state controllers.

### Testing Site Explorer with the BMC Explorer CLI

Use `bmc-explorer-cli` to exercise the same `BmcEndpointExplorer` report-generation code as Site Explorer against a live BMC without a running NICo deployment or database. **The report writes as JSON to `stdout`**, and diagnostic logs write to `stderr`. Because `bmc-explorer-cli` takes `--password` as a command argument—which other local users may see in process listings—run it only on a trusted test machine:

```bash
(
  set -e
  read -rs -p 'BMC password: ' BMC_PASSWORD
  printf '\n'
  cargo build -p bmc-explorer-cli
  cargo run -q -p bmc-explorer-cli -- \
    --username admin \
    --password "$BMC_PASSWORD" \
    --boot-mac 00:11:22:33:44:55 \
    --bmc-port 443 \
    192.0.2.10
)
```

- `--boot-mac` is the MAC address of the interface from which the host boots (the host-facing `pf0` MAC of the primary DPU for managed-DPU hosts, or the selected primary NIC for zero-DPU hosts). Use the same MAC across `bmc-explorer-cli` and `bmc-validate`. Omit it only when the platform does not require a selected boot interface. Refer to [Boot Interfaces and DPU Policies](../provisioning/boot-interfaces-and-dpu-modes.md).
- `--bmc-port` specifies the BMC HTTPS port (default `443`).
- `--benchmark <iterations>` repeats exploration and suppresses the JSON report for timing checks.

### Optional BMC Mock Coverage

A BMC mock is optional but strongly recommended for a new vendor or a platform with a distinct Redfish surface so CI preserves discovery, inventory, driver selection, and provisioning behavior after physical hardware access ends:

1. Add a platform module under `crates/bmc-mock/src/hw/`, following an existing platform such as `dell_poweredge_r750.rs` or `supermicro_gb300_nvl.rs`.
1. Register the module in `crates/bmc-mock/src/hw/mod.rs` and add a typed `HardwareType` variant in `crates/bmc-mock/src/lib.rs`.
1. Wire the variant through `crates/bmc-mock/src/machine_info.rs` so DPU count and type, vendor and product identity, Redfish version, manager, system, chassis, discovery, firmware inventory, and OEM behavior match the live BMC responses relevant to the test.
1. Add focused tests for the behavior the hardware contribution changes, such as driver selection, vendor detection, inventory, NIC-mode detection, or provisioning.

## Pull Request Checklist and Evidence

1. Pass `bmc-validate --validate` to `nico-ready` (exit code `0`) without `--driver` pins, review any `Skipped`/`Unsupported` checks, and confirm `bmc-explorer-cli` produces the expected `EndpointExplorationReport`.
1. When possible, validate affected lifecycle transitions through a running NICo deployment with `bmc_backend = "drivers"`—including paths the standalone validator does not exercise, such as firmware flashing and host Secure Boot disablement—along with ingestion, boot order, SOL, lockdown, credential rotation, instance lifecycle, and reprovisioning. Refer to [Quick Start Guide](../getting-started/quick-start.md), [Ingesting Hosts](../provisioning/ingesting-hosts.md), [Managed Host State Diagrams](../architecture/state_machines/managedhost.md), [DPU Lifecycle Management](../dpu-management/dpu-lifecycle-management.md), and [Firmware Updates](../operations/firmware-updates.md).
1. Follow the [contribution process](https://github.com/dsx-ai-factory/infra-controller/blob/main/CONTRIBUTING.md) and [pull request scope](https://github.com/dsx-ai-factory/infra-controller/blob/main/AGENTS.md#pull-request-scope): keep each code pull request within two review domains (use a standalone or stacked pull request when dependency updates and code changes span more than two domains), put the [Hardware Compatibility List](../hcl.md) update and other documentation in a separate pull request, link related pull requests, the agreed issue, and upstream `nv-redfish` releases, and sign off and cryptographically sign every commit.

Include the following evidence in the pull request:

- Hardware OEM, model, and SKU
- BMC, BIOS, DPU, and NIC firmware versions that apply
- `bmc-validate --validate`, `bmc-explorer-cli`, and lifecycle paths tested, with results
- Any operation that could not be tested and why
- Any difference between the live Redfish surface and optional mock coverage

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

## Legacy `libredfish` Path (Deprecated)

<Warning title="Deprecated legacy path">

`libredfish` is deprecated and scheduled for removal once remaining operations finish migrating to `bmc-backend` and `bmc-drivers`. Use this section only when maintaining existing `libredfish` code or debugging an unmigrated operation on a site still running `bmc_backend = "libredfish"`. Do not add new hardware platforms to `libredfish`.

</Warning>

### Legacy Client Structure

In the legacy [libredfish](https://github.com/dsx-ai-factory/libredfish) repository:

- `libredfish/src/model/service_root.rs` defines `RedfishVendor` and `ServiceRoot::vendor()` detection.
- `libredfish/src/standard.rs` defines `RedfishStandard` and dispatches vendor implementations in `set_vendor`.
- `libredfish/src/<vendor>.rs` implements the monolithic `Redfish` trait per vendor (`machine_setup`, `lockdown`, `set_boot_order_dpu_first`, `setup_serial_console`, `change_password`, and polling methods).
- `crates/redfish/src/libredfish/conv.rs` maps `RedfishVendor` to NICo's `BMCVendor` enum.

### Debugging Legacy Operations with the Admin CLI

To exercise a legacy `libredfish` operation directly against a BMC (for example, when comparing behavior against `bmc-validate`), run `nico-admin-cli redfish` only on a trusted test machine—it passes `--password` as a command argument that other local users may see in process listings:

```bash
(
  set -e
  read -rs -p 'BMC password: ' BMC_PASSWORD
  printf '\n'
  cargo build -p nico-admin-cli

  # Example direct Redfish calls through nico-admin-cli (legacy libredfish client)
  cargo run -q -p nico-admin-cli -- redfish \
    --address 192.0.2.10 \
    --username admin \
    --password "$BMC_PASSWORD" \
    get-power-state

  cargo run -q -p nico-admin-cli -- redfish \
    --address 192.0.2.10 \
    --username admin \
    --password "$BMC_PASSWORD" \
    bios-attrs
)
```

To test against a local checkout of `libredfish`, override `libredfish = { path = "libredfish" }` in the workspace `Cargo.toml` before building `nico-admin-cli`, and revert the override before committing.
