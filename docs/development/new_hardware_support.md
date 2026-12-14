# Adding Support for New Hardware

**Use `bmc-validate --validate --end-state nico-ready` for basic hardware qualification.** Run it against the baseboard management controller (BMC) of an isolated test system. Start with [Lifecycle Validation](#lifecycle-validation) for the host and DPU commands, then [assess the result](#assess-the-qualification-result) before testing ingestion in NVIDIA Infra Controller (NICo).

<Note title="Use the BMC Driver Platform for all new hardware">

Add new hardware support through `nv-redfish`-based capability drivers, selection rules, and quirks in `crates/bmc-drivers/`. Do not add new vendors or models to `libredfish`.

NICo has deprecated the `libredfish` backend but still supports it for backward compatibility during migration. Limit `libredfish` changes to fixes for existing operations on supported hardware.

</Note>

If a BIOS or BMC firmware update breaks a working system, start with [Getting Redfish Library Fixes into NICo](#getting-redfish-library-fixes-into-nico). You might need a newer library release rather than a new driver.

## How the Driver Platform Works

1. **Identify the hardware.** NICo builds a `PlatformIdentity` from the Redfish service root, manager, primary system, chassis, and non-drive firmware inventory.
1. **Select drivers.** `Rules` match that identity independently for each capability, such as power control or boot order. A capability without a matching rule defaults to `standard` or `unsupported`. Matching rules can also add `Quirk` flags that adjust a driver's behavior for particular hardware or firmware.
1. **Test the selection.** `bmc-validate --validate` runs a host or DPU lifecycle sequence followed by read checks. Add `--plan` to preview that sequence without running it.

For the capability defaults and selection algorithm, refer to [BMC Driver Platform](../architecture/redfish/bmc_driver_platform.md).

## Before You Start

1. Check the [Hardware Compatibility List](../hcl.md) and [existing issues](https://github.com/dsx-ai-factory/infra-controller/issues). In the [GitHub issue chooser](https://github.com/dsx-ai-factory/infra-controller/issues/new/choose), choose **Hardware Support / Onboarding** for a new platform or **Bug Report** for a regression. Agree on scope with the maintainers and record any time limit on hardware access.
1. Identify the operations you need to test. For a managed host, include power control, boot order, UEFI Secure Boot, firmware update, and Serial-over-LAN (SOL). Record missing or OEM-only operations. Refer to [Redfish Workflow](../architecture/redfish_workflow.md).
1. Use a test system without tenant data. Confirm that the test machine can reach the BMC directly over HTTPS. For drivers that restart or reset over IPMI, verify direct IPMI connectivity and install `/usr/bin/ipmitool` on the machine running the validator. DPU mode changes also require access to the host BMC.

Maintain access to the physical device through qualification. Maintainers and CI might only have access to your tests and sanitized captures. Remove credentials, session tokens, addresses, serial numbers, and other site-specific data before sharing evidence.

## Validating Drivers Against a Live BMC with `bmc-validate`

`bmc-validate` uses the same compiled drivers and `bmc-runtime` connection code as NICo controllers. It discovers the BMC directly with the credentials you supply and selects drivers from compiled rules plus any `--driver` overrides. It does not use the site's stored report, credential store, `nico-bmc-proxy`, or `bmc_driver_rules`.

Run these Bash examples from the workspace root. Replace the example addresses, usernames, and MAC addresses with those of your test system. Both tools default to HTTPS port `443`; use `--port` for `bmc-validate` and `--bmc-port` for `bmc-explorer-cli` to change it.

```bash
cargo build -p bmc-driver-validator -p bmc-explorer-cli
cargo run -q -p bmc-driver-validator -- --help
```

### Lifecycle Validation

<Warning title="Use an isolated test system">

`--validate` can replace passwords, create and delete accounts, change BIOS and boot settings, reset the BMC, and power-cycle the host or DPU. Never run it on production hardware or a system carrying tenant data.

The validator chooses the DPU sequence only when the `dpu` capability resolves to a driver. An unrecognized DPU can receive the host sequence. **Stop if the plan does not match the device.**

</Warning>

Choose [Host Validation](#host-validation) or [DPU Validation](#dpu-validation). Both examples preview the full sequence with `--validate --plan`. Check the target, selected drivers, `apply` steps, and missing inputs. Type `VALIDATE` to run the sequence. Any other answer stops the Bash subshell with status `1` before validation. The subshell keeps the exported credentials out of your parent shell.

For read-only checks, refer to [Inspect the BMC Without Changing Its Configuration](#inspect-the-bmc-without-changing-its-configuration).

`--validate` requires `--new-password` or `BMC_NEW_PASSWORD`, even with `--plan`. Supply the factory password as `BMC_PASSWORD` and the replacement as `BMC_NEW_PASSWORD`. On a repeat run, the validator can use the replacement if the BMC rejects the factory password and already accepts the replacement. Keep both available for recovery.

Both sequences test account policy and account creation and deletion, reset the BMC, and configure its clock before device-specific setup and read checks. The plan marks unsupported operations and checks that lack inputs. For example, omitting `--ntp-server` skips NTP configuration.

#### Host Validation

The host sequence includes boot-order configuration, console setup, power cycling, and lockdown when supported. For `--boot-mac`, supply the MAC of the interface that should boot first. A managed-DPU host normally boots from the primary DPU's host-facing interface but can use a declared integrated HostInband NIC instead. A zero-DPU host uses its selected host NIC. Refer to [Boot Interfaces and DPU Policies](../provisioning/boot-interfaces-and-dpu-modes.md).

The example assumes an empty current UEFI password. If the firmware has a password, prompt for and export `BMC_CURRENT_UEFI_PASSWORD` inside the subshell before running the command. Explicit `--current-uefi-password` or `BMC_CURRENT_UEFI_PASSWORD` requires `--uefi-password` or `BMC_UEFI_PASSWORD`. Omitting the new UEFI password skips the password change.

```bash
(
  set -e
  unset BMC_HOST_PASSWORD BMC_CURRENT_UEFI_PASSWORD
  read -rs -p 'Factory BMC password: ' BMC_PASSWORD; printf '\n'
  read -rs -p 'Replacement BMC password: ' BMC_NEW_PASSWORD; printf '\n'
  read -rs -p 'New UEFI setup password: ' BMC_UEFI_PASSWORD; printf '\n'
  export BMC_PASSWORD BMC_NEW_PASSWORD BMC_UEFI_PASSWORD

  host=(--username admin --boot-mac 00:11:22:33:44:55 --ntp-server 192.0.2.1 192.0.2.10)
  cargo run -q -p bmc-driver-validator -- --validate --plan "${host[@]}"
  read -r -p 'Type VALIDATE to change the host and BMC: ' confirm
  [[ "$confirm" == VALIDATE ]] || exit 1

  cargo run -q -p bmc-driver-validator -- \
    --validate --end-state nico-ready --verbose "${host[@]}"
)
```

Repeat `--ntp-server` for multiple servers. Use `--bios-profile <PATH>` for a JSON object of additional BIOS attributes to apply and check. Add optional flags to the `host` array so the preview and the run use the same inputs:

- `--super-nics <COUNT>` supplies the expected ConnectX-9 count. On a supported host, `super_nic.enable_east_west` can change settings **without** `--allow-ac-cycle`. They can take effect on a later AC cycle.
- `--allow-ac-cycle` permits `power.ac_cycle` to cut and restore host AC power. With `--super-nics`, `super_nic.east_west_in_effect` polls the settings after the cycle; it does not initiate one.
- `--allow-storage-erase` permits `storage.decommission_controller` to erase boot drives and `storage.create_volume` to recreate the boot volume. The checks skip a missing boot controller or one that reports no drives.

#### DPU Validation

`dpu.nic_mode` changes between NIC and DPU modes, power-cycling the **host** on each transition. A successful check leaves the device in DPU mode. The validator skips this check without `--host-bmc`. Supply `--host-bmc <IP[:PORT]>`, `--host-username`, and `--host-password` or `BMC_HOST_PASSWORD` together. The host port defaults to `443`.

```bash
(
  set -e
  unset BMC_UEFI_PASSWORD BMC_CURRENT_UEFI_PASSWORD
  read -rs -p 'Factory DPU BMC password: ' BMC_PASSWORD; printf '\n'
  read -rs -p 'Replacement DPU BMC password: ' BMC_NEW_PASSWORD; printf '\n'
  read -rs -p 'Host BMC password: ' BMC_HOST_PASSWORD; printf '\n'
  export BMC_PASSWORD BMC_NEW_PASSWORD BMC_HOST_PASSWORD

  dpu=(--username root --host-bmc 192.0.2.20 --host-username admin 192.0.2.10)
  cargo run -q -p bmc-driver-validator -- --validate --plan "${dpu[@]}"
  read -r -p 'Type VALIDATE to change the DPU and power-cycle the host: ' confirm
  [[ "$confirm" == VALIDATE ]] || exit 1

  cargo run -q -p bmc-driver-validator -- \
    --validate --end-state nico-ready --verbose "${dpu[@]}"
)
```

On supported DPUs, `secure_boot.enable` enables Secure Boot. Add `--pk-pem <PATH>` to the `dpu` array to enroll a platform key from a PEM file. The DPU sequence does not enable lockdown.

#### Assess the Qualification Result

**Basic qualification passes** when the full `nico-ready` run without `--plan` or `--driver` exits `0` and every required validator check for the target hardware ran and passed. Review the summary: `Skipped` and `Unsupported` do not cause a nonzero exit. If either applies to a required check, supply the missing inputs or resolve the driver issue and rerun validation.

`nico-ready` is the requested end state, not proof of ingestion readiness. The validator does not flash firmware or test host Secure Boot disablement. If the required checks pass, proceed to [Verify Ingestion and Submit Evidence](#verify-ingestion-and-submit-evidence). Otherwise, refer to [Diagnostics and Exit Codes](#diagnostics-and-exit-codes) and [Run Read Checks and Diagnose Failures](#run-read-checks-and-diagnose-failures).

#### End States and Factory Resets

Both `--end-state` and `--factory-reset-first` require `--validate`. The default `--end-state nico-ready` leaves the applied settings in place after the read checks.

- **Return to factory settings:** `--end-state factory` adds steps to lift lockdown, clear the UEFI password, reset the BIOS, and factory-reset the BMC. The validator attempts to clear the password only if the change passed or returned `Unconfirmed`. A failed attempt blocks the BIOS reset, but the BMC reset can still run. After the BMC resets, the validator checks that it accepts the factory password.
- **Repeat a previous validation:** `--factory-reset-first` attempts the reset sequence before validation, then reopens the session and takes ownership again. To clear the UEFI password from the previous run, supply that value as `BMC_UEFI_PASSWORD`, **not** `BMC_CURRENT_UEFI_PASSWORD`. The validator also uses it as the new password during validation. A failed or blocked reset step stops validation.

Without `BMC_UEFI_PASSWORD` or `--uefi-password`, the validator skips the step that clears the password. A BIOS reset can leave the host at a password prompt. Verify the actual password and hardware state after either reset sequence.

### Diagnostics and Exit Codes

`-v` or `--verbose` streams driver calls, task polling, restarts, and status reads for apply checks to `stderr`.

| Exit code | Meaning and next step |
| --- | --- |
| `0` | The plan succeeded or no check failed and the validator recorded no unrestored changes. Review `Skipped` and `Unsupported` before accepting the result. |
| `1` | At least one check returned `Fail`, `Unconfirmed`, or `Unreachable`. Investigate the first failure and its blocked dependents. |
| `2` | Argument parsing, input loading, ownership, discovery, selection, planning, or connection failed. A password change or an earlier reset can already have occurred. Confirm credentials before retrying. |
| `3` | The validator could not confirm restoration, including after an apply timeout. This takes precedence over `1`. Inspect the unrestored summary and verify power, NIC mode, and other affected settings before returning the device to service. |

### Inspect the BMC Without Changing Its Configuration

<Warning title="Clear credentials from previous runs">

Unless you pass `--plan`, `--new-password` or `BMC_NEW_PASSWORD` starts ownership takeover **before discovery**, even for `--only` or a run without `--validate`. A later failure can leave the password changed. Clear unrelated host and UEFI credentials as well.

</Warning>

Start a fresh shell for each BMC. Set `BMC_PASSWORD` to the password the BMC accepts. The validator reads it instead of `--password`, keeping it out of the command arguments. Run `unset BMC_PASSWORD` when you finish the read checks and driver comparisons. If the password changes, repeat this step with the new value before making more reads.

```bash
unset BMC_PASSWORD BMC_NEW_PASSWORD BMC_HOST_PASSWORD
unset BMC_UEFI_PASSWORD BMC_CURRENT_UEFI_PASSWORD
read -rs -p 'BMC password: ' BMC_PASSWORD && printf '\n' && export BMC_PASSWORD

cargo run -q -p bmc-driver-validator -- \
  --username admin --boot-mac 00:11:22:33:44:55 --plan 192.0.2.10
```

`--plan` discovers the BMC and prints the service root, system, manager, chassis, driver selections, quirks, and planned checks. It neither changes passwords nor runs checks. A factory BMC that refuses inventory reads until you change its password can block discovery. Confirm the device's first-login requirements and arrange an authorized password change before continuing.

For host boot-order checks, use the same `--boot-mac` in both tools as in [Host Validation](#host-validation).

### Check the Exploration Report

`bmc-explorer-cli` runs Site Explorer's `BmcEndpointExplorer` without a deployment or database. It requires `--password`, which exposes the expanded argument in process listings. Run it only on a trusted test machine.

```bash
cargo run -q -p bmc-explorer-cli -- \
  --username admin --password "$BMC_PASSWORD" \
  --boot-mac 00:11:22:33:44:55 --bmc-port 443 192.0.2.10
```

The explorer writes the JSON `EndpointExplorationReport` to `stdout` and diagnostics to `stderr`. Check the vendor and model, systems, managers, chassis, network adapters, firmware inventory, and boot interface. `--benchmark <iterations>` repeats exploration and prints timing instead of the report.

Use the projected identity for rule matchers. On a site, refer to [Previewing Driver Selection Before Switching](../configuration/bmc-drivers.md#previewing-driver-selection-before-switching). Without a deployment, check the report's non-drive `FirmwareInventory` entries. `bmc-validate --only firmware` shows driver inventory values, which can differ from the normalized versions in the report.

### Run Read Checks and Diagnose Failures

With `BMC_NEW_PASSWORD` unset, omit `--validate`, `--check`, and `--new-password` to run the read checks. These checks do not configure the device, but can request work such as signed attestation measurements. `--jobs` controls concurrency (default `4`, effective minimum `1`). Use `--only` to narrow the run to specific capabilities:

```bash
RUST_LOG=warn cargo run -q -p bmc-driver-validator -- \
  --username admin --only power,bios,lockdown 192.0.2.10
```

Compare the reported state with what the site needs. A successful read can report BIOS differences, disabled Secure Boot, or disabled lockdown.

- **Discovery fails:** Check connectivity, credentials, and the failing Redfish response. `RUST_LOG=warn` or `RUST_LOG=debug` sends library diagnostics, including failed request URLs and HTTP status codes, to `stderr`. To inspect the service root, run `curl --user admin https://192.0.2.10/redfish/v1/` with the BMC's trusted certificate. `curl` prompts for the password.
- **Selection fails or picks the wrong driver:** Compare the identity and deciding rules with `crates/bmc-drivers/src/rules.rs`. For an ambiguity, inspect the tied rule IDs and narrow their matchers.
- **A check reports `Skipped` or `Unsupported`:** Supply the missing input named in the plan, or determine whether the selected driver supports the operation. A `Blocked` check depends on an earlier unsuccessful step.
- **A driver call fails:** Isolate the check or try a different compiled driver before changing code.

`--check` runs the named checks without their lifecycle prerequisites. **Some checks mutate hardware.** Preview the same arguments with `--plan` first. This example selects only status reads:

```bash
cargo run -q -p bmc-driver-validator -- \
  --username admin --boot-mac 00:11:22:33:44:55 \
  --check power.state,bios.status,boot_order.status 192.0.2.10
```

`--only` and `--check` each accept repeated or comma-separated values. They conflict with each other and with `--validate`. An unknown check ID lists the known IDs and exits `2` after discovery.

## Implementing Drivers, Rules, and Quirks

### Choose the Narrowest Extension Point

If the compiled selection already works, proceed to [Lifecycle Validation](#lifecycle-validation). Otherwise, test candidate drivers with `--driver`. Supply a compiled driver ID alone or use `capability=driver-id`, `capability=standard`, or `capability=unsupported`. Pin each capability at most once.

```bash
cargo run -q -p bmc-driver-validator -- \
  --username admin --driver power=standard --driver ami-megarac-lockdown 192.0.2.10
```

1. **Add a selection `Rule`** in `crates/bmc-drivers/src/rules.rs` if an existing driver works but the compiled rules do not select it. Use `.standard([...])` to restore a capability's standard driver or `.unsupported([...])` to mark a capability unavailable.
1. **Add a `Quirk`** if only one behavior differs on a specific model or firmware release. Add a variant to `crates/bmc-platform/src/quirk.rs`, check `cx.has_quirk(...)` in the driver, and attach the flag in a narrowly scoped rule. All matching rules contribute quirks.
1. **Add a capability driver** if no existing driver implements the required workflow:
   - Create `crates/bmc-drivers/src/<capability>/<vendor>/<family>.rs` implementing the capability trait from `crates/bmc-platform/src/capabilities/`, and expose the module from `crates/bmc-drivers/src/<capability>/mod.rs` (`pub(crate) mod <vendor>;`) and `<vendor>/mod.rs` (`pub(crate) mod <family>;`).
   - Register the driver in `drivers!` in `crates/bmc-drivers/src/drivers.rs` with a unique kebab-case wire ID (`<vendor>-<family>-<capability>`).
   - Select the driver in a rule in `crates/bmc-drivers/src/rules.rs`.

To select an existing driver or quirk at one site without rebuilding NICo, refer to [BMC Drivers Configuration](../configuration/bmc-drivers.md#overriding-driver-selection-bmc_driver_rules).

### Compiled Rule Matchers and Precedence

`derived_precedence()` uses the most specific identity field, not the rule's position in the file. Version matchers add specificity within a tier. Reserve `ManagerMacAddress` for site overrides. Refer to [Rule-Based Selection, Precedence, and Quirks](../architecture/redfish/bmc_driver_platform.md#rule-based-selection-precedence-and-quirks).

`rules.rs` imports `IdentityMatcher` as `Match`. Use helpers such as `Match::vendor`, `Match::exact`, `Match::contains`, and `Match::version_below`. For a prefix or an inclusive version range, use `Match::new` with `MatchPattern::Prefix` or `MatchPattern::FirmwareVersionRange`.

#### Example: Driver, Catalogue Registration, and Rule

This example adapts `crates/bmc-drivers/src/power/hpe/ilo.rs` for a fictional Acme BMC that needs a graceful restart instead of `ForceRestart`. It delegates other requests to `StandardPower`:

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

Expose `acme` in `power/mod.rs` and `bmc` in `power/acme/mod.rs`. Add the `AcmeBmcPower` entry to the existing `Power` block in `drivers!` (`crates/bmc-drivers/src/drivers.rs`):

```rust
    Power as power, with_power: Power = power::standard::StandardPower {
        AcmeBmcPower = "acme-bmc-power" => power::acme::bmc::AcmePower,
        // ...
    }
```

In `built_ins()` in `crates/bmc-drivers/src/rules.rs`, select the driver for Acme BMCs. In this example, Acme lacks Secure Boot, and only X100 systems with manager firmware below `2.1.0` need IPMI restarts:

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

### Driver Implementation Best Practices

- **Reuse standard behavior.** When the capability has a standard driver, implement `standard()` and override only the methods that differ.
- **Keep drivers stateless.** Use the operation context (`OpCx`) for transport, identity, and quirks. Keep pure helpers beside their callers, shared resource access on `resources::RedfishResourcesExt`, and capability-specific workflows in `<capability>/support.rs`.
- **Prefer typed `nv-redfish` wrappers and advertised actions.** Use `cx.service_root()`, `cx.system()`, `cx.manager()`, and `cx.action()`. Isolate any firmware-specific workaround for a missing or unreadable link.
- **Make writes idempotent.** Check current and pending values before writing. Skip missing optional `BiosAttribute` entries. Use `cx.fresh()` to re-read a resource after a change. Return driver-managed BIOS attribute names or patterns from `reserved_bios_attributes()` so user profiles cannot overwrite them.
- **Report asynchronous work.** Return `DriverOutcome::complete()` for an inline change or a state that already holds. For a Redfish task or vendor job, wrap the `OperationReference` in `DriverOutcome::accepted(reference)`. Combine outcomes with `.merge()` to preserve every reference. Implement status reads so callers can poll and restart the host when necessary.
- **Preserve `PlatformError` contracts.**
  - Return `PlatformError::NotSent` only when preparation fails before any mutation is dispatched; never return `NotSent` after an earlier mutation in a composed operation has started.
  - Return `PlatformError::NotReady` when the BMC cannot yet answer for a supported resource (such as BIOS settings immediately after a BMC reset) so controllers retry instead of failing permanently.
  - Return `PlatformError::LockedDown` when lockdown blocks a write, and `PlatformError::Unsupported` when a sub-operation is unavailable on the platform.

## Contributing Upstream Redfish Fixes

If a library cannot read a response or issue the request the firmware expects, reproduce the failure in the library that handles the operation. Include a regression test and check that older firmware still works.

### `nv-redfish`

Site Explorer, hardware health collectors, and the BMC Driver Platform use [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish). Distinguish a library-level response repair from a NICo driver quirk:

- **Missing schema or action:** Add typed support upstream. Enable the relevant Cargo feature in `crates/bmc-drivers/Cargo.toml` and, if a capability trait uses it, `crates/bmc-platform/Cargo.toml`.
- **Malformed document:** In the upstream `nv-redfish-quirks` crate, `BmcQuirks::classify()` matches `RootEvidence` against additive rules in `quirks/src/platform.rs`. Scope the quirk to the affected service roots. Register the document type and repair in `quirks/src/rules.rs` and test both affected and unaffected responses. Keep navigation workarounds in the `nv-redfish` wrappers that use the classification.

### `libredfish`

For a compatibility fix in [libredfish](https://github.com/dsx-ai-factory/libredfish), start with the existing vendor implementation of `Redfish`. `ServiceRoot::vendor()` in `src/model/service_root.rs` identifies the vendor, and `RedfishStandard::set_vendor` in `src/standard.rs` selects the implementation. Check the affected method before changing shared behavior.

Test the failing operation on the affected firmware and a previously working version. `bmc-validate` exercises the capability drivers, not `libredfish`. For direct comparison commands, refer to [Checking the libredfish Client](#checking-the-libredfish-client).

For either library, link the upstream fix to the NICo issue and follow [Getting Redfish Library Fixes into NICo](#getting-redfish-library-fixes-into-nico).

## Exploration and Other Changes in NICo

Beyond `crates/bmc-drivers/`, check whether the new hardware requires exploration, vendor-classification, or mock updates:

### `BMCVendor`, `HwType`, and State Controllers

- **`BMCVendor` (`crates/bmc-vendor/src/lib.rs`):** If NICo needs to distinguish a new vendor, add a variant to `BMCVendor` and extend `From<&str>` and `from_udev_dmi()` as applicable. This is NICo's vendor classification, separate from `libredfish` vendor detection.
- **`HwType` (`crates/bmc-explorer/src/hw/mod.rs`):** For a hardware type with distinct exploration behavior, add a `HwType` variant mapping to `BMCVendor` through `bmc_vendor()` and add a matching module under `crates/bmc-explorer/src/hw/`.
- **State controllers (`crates/machine-controller/src/handler.rs`):** Prefer expressing hardware deviations through capability traits and `Quirk` flags in `crates/bmc-drivers/` rather than adding new `bmc_vendor().is_*()` branches in state controllers.

### Optional BMC Mock Coverage

A BMC mock is optional but strongly recommended for a new vendor or a platform with a distinct Redfish surface so CI preserves discovery, inventory, driver selection, and provisioning behavior after physical hardware access ends:

1. Add a platform module under `crates/bmc-mock/src/hw/`, following an existing platform such as `dell_poweredge_r750.rs` or `supermicro_gb300_nvl.rs`.
1. Register the module in `crates/bmc-mock/src/hw/mod.rs` and add a typed `HardwareType` variant in `crates/bmc-mock/src/lib.rs`.
1. Wire the variant through `crates/bmc-mock/src/machine_info.rs` so DPU count and type, vendor and product identity, Redfish version, manager, system, chassis, discovery, firmware inventory, and OEM behavior match the live BMC responses relevant to the test.
1. Add focused tests for the behavior the hardware contribution changes, such as driver selection, vendor detection, inventory, NIC-mode detection, or provisioning.

### Test the Driver and Rule

Test both sides of the rule boundary. For the Acme example, verify that an X100 below `2.1.0` uses IPMI for restarts, an X100 at `2.1.0` uses the graceful Redfish restart, and another vendor keeps its original selection. Test status polling if the driver starts asynchronous work.

```bash
cargo test -p bmc-drivers
```

`every_rule_names_compiled_drivers_of_the_right_capability` checks catalogue integrity. Repeat discovery and read checks on the device **without** `--driver` to confirm that the compiled rules select the intended driver and quirks. Then repeat [Lifecycle Validation](#lifecycle-validation).

## Verify Ingestion and Submit Evidence

1. Confirm that `bmc-explorer-cli` reports the expected hardware and that the device passed [basic qualification](#assess-the-qualification-result).
1. In a test deployment, preview site rules and verify the configured credential and proxy paths with `bmc_backend = "drivers"`. Refer to [BMC Drivers Configuration](../configuration/bmc-drivers.md) and [Ingesting Hosts](../provisioning/ingesting-hosts.md).
1. Exercise affected lifecycle operations separately, including firmware updates, host Secure Boot, boot order, SOL, lockdown, credential rotation, instance provisioning and release, and reprovisioning as applicable. Refer to [Managed Host State Diagrams](../architecture/state_machines/managedhost.md), [DPU Lifecycle Management](../dpu-management/dpu-lifecycle-management.md), and [Firmware Updates](../operations/firmware-updates.md).
1. Record the OEM, model, SKU, relevant firmware versions, commands and results, mock differences, and any untested paths and reasons. Do not claim ingestion support based only on a standalone validator run.
1. Follow the [contribution process](https://github.com/dsx-ai-factory/infra-controller/blob/main/CONTRIBUTING.md) and [pull request scope](https://github.com/dsx-ai-factory/infra-controller/blob/main/AGENTS.md#pull-request-scope). Limit each code pull request to two review domains. Put the [Hardware Compatibility List](../hcl.md) update and other documentation in a separate pull request. Link the related pull requests, agreed issue, and upstream releases. Sign off and cryptographically sign each commit.

## Getting Redfish Library Fixes into NICo

This process covers fixes in both `nv-redfish` and `libredfish`. For the deprecated `libredfish` backend, it covers compatibility fixes for supported hardware, not new platform support.

A firmware update can change which Redfish resources a BMC exposes, where it accepts writes, or which values it accepts. A listed SKU or a firmware version above a tested version does not establish compatibility. The [Hardware Compatibility List](../hcl.md) records specific combinations, not a guarantee for every later BIOS or BMC release.

<Warning title="Stage firmware changes before production rollout">

Keep production hosts on the last validated firmware combination. A vendor release does not trigger automatic NICo requalification. Test the exact SKU, BIOS, BMC firmware, NICo release, and backend together outside production before changing the site's [expected firmware versions](../operations/firmware-updates.md#set-the-expected-versions).

</Warning>

### Identify the Library and Version

Check which client handles the failing operation in the release you run. On releases with `bmc_backend`, `"libredfish"` selects the compatibility client for migrated operations, and `"drivers"` selects drivers built on `nv-redfish`. Some operations use one library regardless of the switch. Refer to [Redfish Libraries](../architecture/redfish_workflow.md#redfish-libraries).

From a NICo checkout containing the release tag, replace `v2.1.0` with the exact tag you deployed:

```bash
tag=v2.1.0
git grep -E '^(libredfish|nv-redfish[^ ]*) = ' "$tag" -- Cargo.toml
git grep -A 2 -E '^name = "(libredfish|nv-redfish[^"]*)"$' "$tag" -- Cargo.lock
```

- **`libredfish`:** Read the Git `tag` in `Cargo.toml` and the `source` revision in `Cargo.lock`. The package's `version` field alone does not identify the upstream tag.
- **`nv-redfish` and companion crates:** `Cargo.toml` declares crates.io version requirements. `Cargo.lock` records the exact resolved versions. If multiple versions appear, check which one the affected component uses.

Compare those versions with the upstream release containing the fix. A change on `main` does not update an existing `release/vX.Y` branch or a published NICo tag.

### Example: Supermicro BIOS Setup Returns HTTP 405

The [Supermicro B300 report](https://github.com/dsx-ai-factory/infra-controller/issues/10113) describes a BIOS setup failure with [NICo v2.1.0](https://github.com/dsx-ai-factory/infra-controller/blob/v2.1.0/Cargo.toml), which uses `libredfish` `v0.47.5`. On affected BMCs, a `PATCH` to the read-only active BIOS resource returns HTTP `405`. The BMC advertises a separate writable resource in `@Redfish.Settings.SettingsObject`.

The [upstream fix](https://github.com/dsx-ai-factory/libredfish/pull/146) first shipped in [libredfish v0.47.8](https://github.com/dsx-ai-factory/libredfish/releases/tag/v0.47.8). The [NICo dependency update](https://github.com/dsx-ai-factory/infra-controller/pull/7114) brought it to `main`. The [NICo v2.3.0 lockfile](https://github.com/dsx-ai-factory/infra-controller/blob/v2.3.0/Cargo.lock) records a later library tag that includes the fix. Check the target release's lockfile and upgrade eligibility before planning a move.

### Request a Fix or Backport

1. Open a [NICo bug report](https://github.com/dsx-ai-factory/infra-controller/issues/new/choose). Include the vendor, model, SKU, exact BIOS and BMC firmware versions, NICo tag, backend, and both library versions. Provide the last working combination, reproduction steps, sanitized request and response, HTTP status, operational impact, and any workaround. Offer hardware access or test results when possible.
1. Link the upstream fix and the first library release that contains it. If no fix exists, refer to [Contributing Upstream Redfish Fixes](#contributing-upstream-redfish-fixes). Both libraries deliver fixes in new versions, such as patch or minor releases. Do not patch an older published version in place.
1. Update the dependency on `main` first. For `libredfish`, select the new Git tag. For `nv-redfish`, update the relevant workspace crate requirements together. Regenerate `Cargo.lock`, review the resolved changes, and test affected and previously working hardware.
1. If the release tier permits it, anyone can open a backport pull request against `release/vX.Y`. Link the original library fix and the NICo change on `main`. Maintainers review the impact, risk, and required approvals. A request does not guarantee a backport or a patch release.
1. Before deploying, confirm the fix in the final [NICo release](https://github.com/dsx-ai-factory/infra-controller/releases) and repeat the failing operation on the affected hardware.

### Choose a Path by Release Tier

Use the [Support Policy](../../RELEASE.md#support-policy) to identify the tier. The [Fix Backporting](../../RELEASE.md#fix-backporting) criteria apply to both the defect and the proposed dependency update.

| Release tier | What to do |
| --- | --- |
| Current | Request a backport for a bug fix under the normal criteria. Critical, High, and Medium fixes qualify for consideration. New hardware features belong on `main`. |
| Maintenance | Request review only for Critical or High fixes. Maintenance excludes changes, including version bumps of major dependencies. If the update falls into that category, plan an upgrade to Current. |
| End-of-Life (EOL) | No backports. Upgrade to a Maintenance or Current release that includes the fix. |
| Older than EOL | No supported upgrade path exists. Contact the maintainers about migration or plan a fresh Current deployment and re-ingest hosts. |

Severity depends on impact. A BIOS failure that blocks ingestion on supported hardware can meet the High criterion for an unusable major feature. A practical workaround can change the assessment. Refer to [Upgrade and Downgrade Support](../../RELEASE.md#upgrade-and-downgrade-support) before choosing a target.

### Site-Owned Builds

If you update either dependency in a fork while awaiting a fix or after EOL, your site owns validation and support for that build. NICo maintainers do not validate or support it as a tagged release. A newer library can change behavior on other systems. Regression-test every deployed model and firmware combination, record the exact dependency revisions, and report the results in the NICo issue.

### Checking the libredfish Client

To compare legacy reads with driver results, run these direct commands on a trusted test machine. The password appears in the process arguments.

```bash
(
  set -e
  read -rs -p 'BMC password: ' BMC_PASSWORD; printf '\n'
  cargo run -q -p nico-admin-cli -- redfish \
    --address 192.0.2.10 --username admin --password "$BMC_PASSWORD" get-power-state
  cargo run -q -p nico-admin-cli -- redfish \
    --address 192.0.2.10 --username admin --password "$BMC_PASSWORD" bios-attrs
)
```

For development with a `libredfish` checkout under the workspace root, replace the workspace dependency with `libredfish = { path = "libredfish" }` before building `nico-admin-cli`. Restore the published dependency and regenerate `Cargo.lock` before submitting the NICo change. Do not commit local checkout paths.
