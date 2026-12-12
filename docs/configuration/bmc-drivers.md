# BMC Drivers Configuration

Configure which BMC client backend `nico-api` uses for migrated Redfish operations, inspect the drivers resolved for each explored BMC, and define site-local driver or quirk overrides when hardware deviates from NICo's compiled rules.

For the crate layout, capability contracts, and selection algorithm, refer to [BMC Driver Platform](../architecture/redfish/bmc_driver_platform.md). For authoring new compiled drivers or running live-BMC qualification with `bmc-validate`, refer to [Adding Support for New Hardware](../development/new_hardware_support.md).

Canonical field reference: [`crates/api-core/src/cfg/README.md`](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#bmcdriverrule--bmc_driver_rules).

<Warning title="Deprecation of libredfish and removal of bmc_backend">

`libredfish` is the legacy BMC client path and is scheduled for removal. The `bmc_backend` configuration key is a migration toggle that will be removed when `libredfish` is retired and all BMC operations use the driver platform unconditionally. Plan to validate your site hardware with `bmc-validate` and switch `bmc_backend` to `"drivers"`.

</Warning>

## Overview

Two top-level `nico-api` configuration keys control the BMC Driver Platform:

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `bmc_backend` | `String` (`"libredfish"` or `"drivers"`) | `"libredfish"` | Migration toggle selecting the backend for BMC operations moved to `bmc-backend`. Scheduled for removal alongside `libredfish`. |
| `bmc_driver_rules` | Array of `BmcDriverRule` tables | `[]` | Site-local rules layered above all compiled rules to override capability drivers or attach firmware quirks. |

Both settings are read at `nico-api` startup. Changing either value requires rolling or restarting `nico-api`. `nico-api` validates `bmc_driver_rules` during startup even while `bmc_backend` is `"libredfish"`, so an invalid rule prevents `nico-api` from starting regardless of the active backend.

### Configuration Layering and Precedence

`nico-api` merges configuration sources in the following order (later sources win):

1. Base configuration TOML file (`--config-path`).
1. Optional site configuration TOML file (`--site-config-path`, rendered from `nico-api.siteConfig.nicoApiSiteConfig` in Helm deployments).
1. Environment variables prefixed with `CARBIDE_API_` (for example, `CARBIDE_API_BMC_BACKEND=drivers`).

If a later layer defines `bmc_driver_rules`, that list replaces any `bmc_driver_rules` list defined in an earlier layer.

## Previewing Driver Selection Before Switching

You can inspect what the compiled rules—plus any configured `bmc_driver_rules`—select for an explored BMC **before** switching `bmc_backend` to `"drivers"`.

Run [`nico-admin-cli site-explorer drivers`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/site-explorer/site-explorer-drivers.md) against an explored BMC IP address:

```bash
nico-admin-cli site-explorer drivers 192.0.2.10
```

For machine-readable output, pass `--format json` (or `yaml` or `csv`) before the subcommand:

```bash
nico-admin-cli --format json site-explorer drivers 192.0.2.10
```

The command prints:

- A table with `Capability`, `Driver`, and `Rule` for every capability. An empty `Rule` column indicates the compiled default (`standard` or `unsupported`).
- `Quirks`: active firmware quirks matched for the BMC, or `none`.
- `Rules`: the BLAKE3 hash of the active rule set.
- `Identity`: the JSON `PlatformIdentity` projected from the BMC's latest stored exploration report (`service_root`, `manager`, `system`, `chassis`, and non-drive `firmware_inventory`). Use these exact field values when authoring `bmc_driver_rules` matchers.

If the endpoint has no stored exploration report, the command returns a not-found error. If the stored report lacks a `service_root` (for example, from an incomplete first exploration or an older binary), the command reports that no drivers are selected until Site Explorer records the service root.

## Enabling the BMC Driver Platform (`bmc_backend`)

### Prerequisites and Behavioral Differences

Verify the following requirements before setting `bmc_backend = "drivers"` on a site:

- **Explored endpoints with a recorded service root:** Moved operations select drivers from each BMC's stored `EndpointExplorationReport`. Operations fail for any BMC that has no explored endpoint or whose latest report has no `service_root`. Run `nico-admin-cli site-explorer drivers <BMC_IP>` on representative hardware to confirm every BMC resolves cleanly with no ambiguity errors.
- **`nico-bmc-proxy` port constraint:** When `bmc_proxy` is enabled, Redfish requests using stored root credentials route through `nico-bmc-proxy`, which requires target BMCs to listen on HTTPS port `443`. Component-manager compute-tray operations authenticate with each tray's own credentials and bypass `nico-bmc-proxy`. IPMI fallback operations dial the BMC without `nico-bmc-proxy` under both `bmc_backend` values.
- **Unmigrated operations:** Any BMC operation that has not moved to `bmc-backend` continues to use `libredfish` under both `bmc_backend = "libredfish"` and `bmc_backend = "drivers"`.
- **Hardware qualification:** For new or unverified hardware models, run `bmc-validate` against a test unit before enabling `"drivers"` in production. Refer to [Validating Drivers Against a Live BMC with `bmc-validate`](../development/new_hardware_support.md#validating-drivers-against-a-live-bmc-with-bmc-validate).

### Site Configuration

Set `bmc_backend = "drivers"` at the top level of the **site TOML** (before any `[section]` table header):

```toml
# Top-level nico-api site TOML
bmc_backend = "drivers"
```

### Applying Configuration Changes

- **Helm deployments:** With `nico-api.siteConfig.enabled: true`, add `bmc_backend = "drivers"` (and any `[[bmc_driver_rules]]` entries) to `nico-api.siteConfig.nicoApiSiteConfig` in your site values file and apply the updated Helm release. Updating `siteConfig` changes the `nico-api` Deployment configuration checksum and triggers a rolling restart.
- **Directly managed TOML:** Edit the file passed to `--site-config-path` and restart `nico-api`.

## Overriding Driver Selection (`bmc_driver_rules`)

Use `[[bmc_driver_rules]]` in site TOML to override the compiled driver selection or attach firmware quirks for hardware that misbehaves before a NICo release updates `crates/bmc-drivers/src/rules.rs`.

Configured rules always outrank compiled rules (`manager_mac_address` rules outrank all other configured rules). For the full precedence and tie-breaking model, refer to [Rule-Based Selection, Precedence, and Quirks](../architecture/redfish/bmc_driver_platform.md#rule-based-selection-precedence-and-quirks).

### Rule Fields

Each `[[bmc_driver_rules]]` table accepts the following fields:

| Field | Type | Required | Default | Description |
| --- | --- | --- | --- | --- |
| `id` | `String` | Yes | — | Nonempty identifier shown in selection output and error messages. Must be unique across all site rules and all compiled rules. Prefix site rule IDs with `site-` to avoid colliding with compiled rule IDs. |
| `matchers` | Array of `IdentityMatcher` | No | `[]` | Conditions that must all hold for the rule to match. An empty list matches every BMC. |
| `selections` | Map of `Capability` to `String` | No | `{}` | Capabilities this rule decides, mapping each capability name from [Capabilities](../architecture/redfish/bmc_driver_platform.md#capabilities) to `"unsupported"`, `"standard"`, or a compiled driver ID from [`crates/bmc-drivers/src/drivers.rs`](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-drivers/src/drivers.rs). |
| `quirks` | Array of `Quirk` strings | No | `[]` | Firmware quirks from [`crates/bmc-platform/src/quirk.rs`](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-platform/src/quirk.rs) in `snake_case`. Quirks are additive across all matching rules. |

Every rule must set at least one entry in `selections` or at least one entry in `quirks`. Capabilities omitted from `selections` keep whatever lower-precedence or compiled rules select. Capabilities with no compiled standard driver (`lockdown`, `storage`, `dpu`, `console`, and `super_nic`) accept only `"unsupported"` or a compiled driver ID for that capability.

### Matcher Fields and Patterns

Each entry in `matchers` has the form `{ field = ..., pattern = { kind = ..., value = ... } }`.

#### Supported `field` Values

- **Service root:** `service_root_vendor`, `service_root_product`, `service_root_oem_key`
- **Selected manager:** `manager_id`, `manager_model`, `manager_firmware`, `manager_mac_address` (matches if any interface on the manager has that MAC address)
- **Primary system:** `system_id`, `system_manufacturer`, `system_model`, `system_sku`, `system_part_number`, `system_bios_version`
- **Any chassis:** `chassis_id`, `chassis_manufacturer`, `chassis_model`, `chassis_part_number` (matches if any chassis in the report matches)
- **Firmware inventory:** `{ firmware_inventory = "<entry-id>" }` (matches the version of the non-drive `FirmwareInventory` entry with that ID, such as `{ firmware_inventory = "UEFI" }`)

#### Supported `pattern` Kinds

| `kind` | `value` Format | Applicable Fields | Semantics |
| --- | --- | --- | --- |
| `exact` | Nonempty string | String fields (not `manager_mac_address`) | Case-sensitive exact match |
| `exact_ascii_case_insensitive` | Nonempty string | String fields (not `manager_mac_address`) | ASCII case-insensitive exact match |
| `prefix` | Nonempty string | String fields (not `manager_mac_address`) | Case-sensitive prefix match |
| `contains` | Nonempty string | String fields (not `manager_mac_address`) | Case-sensitive substring match |
| `contains_ascii_case_insensitive` | Nonempty string | String fields (not `manager_mac_address`) | ASCII case-insensitive substring match |
| `one_of` | Nonempty list of unique nonempty strings | String fields (not `manager_mac_address`) | Case-sensitive exact match against any listed value |
| `version_equal` | Parseable version string | `manager_firmware`, `system_bios_version`, `{ firmware_inventory = "..." }` | Semantic version equality |
| `version_at_least` | Parseable version string | `manager_firmware`, `system_bios_version`, `{ firmware_inventory = "..." }` | Version greater than or equal to bound |
| `version_below` | Parseable version string | `manager_firmware`, `system_bios_version`, `{ firmware_inventory = "..." }` | Version strictly less than bound |
| `firmware_version_range` | `{ minimum = "...", maximum = "..." }` | `manager_firmware`, `system_bios_version`, `{ firmware_inventory = "..." }` | Inclusive range; `minimum` must not exceed `maximum` |
| `mac_address` | MAC string (`:` or `-` separators, any case) | `manager_mac_address` only | Exact MAC address match |

### Example Site TOML Overrides

```toml
# Top-level nico-api site TOML
bmc_backend = "drivers"

# Disable power control on a specific model until firmware is qualified.
[[bmc_driver_rules]]
id = "site-gb300-no-power"
matchers = [
  { field = "system_model", pattern = { kind = "contains", value = "GB300" } },
]
selections = { power = "unsupported" }

# Pin one specific BMC by MAC address to the standard power driver.
# This outranks site-gb300-no-power because it matches manager_mac_address.
[[bmc_driver_rules]]
id = "site-rack12-node3-standard-power"
matchers = [
  { field = "manager_mac_address", pattern = { kind = "mac_address", value = "C4:5A:B1:C8:38:0D" } },
]
selections = { power = "standard" }

# Attach a firmware quirk to a specific BIOS version range on a model.
[[bmc_driver_rules]]
id = "site-lenovo-force-restart-workaround"
matchers = [
  { field = "service_root_vendor", pattern = { kind = "exact_ascii_case_insensitive", value = "Lenovo" } },
  { field = { firmware_inventory = "UEFI" }, pattern = { kind = "firmware_version_range", value = { minimum = "7.10", maximum = "7.12" } } },
]
quirks = ["lenovo_force_restart_hangs"]
```

### Startup Validation Errors

`nico-api` exits at startup if any `[[bmc_driver_rules]]` entry violates rule validation, including:

- An empty or whitespace-only `id`, or an `id` that duplicates another configured rule or any compiled rule in `crates/bmc-drivers/src/rules.rs`.
- A rule with both `selections` and `quirks` empty.
- An unknown driver ID, a driver belonging to a different capability, or `"standard"` for a capability with no compiled standard driver.
- An empty pattern value, empty `one_of` list, duplicate `one_of` value, or duplicate matcher within the same rule.
- A version pattern applied to a non-version field, an unparseable version bound, or a `firmware_version_range` where `minimum` exceeds `maximum`.
- A `mac_address` pattern on a field other than `manager_mac_address`, a non-`mac_address` pattern on `manager_mac_address`, or an invalid MAC address string.
- An unknown key inside a rule when `deny_unknown_fields = true` (when `false`, `nico-api` logs a warning and ignores the unknown key).

## Rollout Verification Checklist

1. Before enabling `"drivers"`, run `nico-admin-cli site-explorer drivers <BMC_IP>` on at least one BMC of each hardware model and firmware generation at the site. Confirm each endpoint has a recorded service root, expected capability drivers, expected quirks, and no ambiguity errors.
1. Add `bmc_backend = "drivers"` (and any needed `[[bmc_driver_rules]]` entries) to the site TOML and apply the change (Helm upgrade or `nico-api` restart).
1. Confirm `nico-api` starts cleanly without configuration errors in pod or service logs.
1. Re-run `nico-admin-cli site-explorer drivers <BMC_IP>` on any BMC targeted by a `[[bmc_driver_rules]]` entry to verify your rule ID appears in the `Rule` column (or your quirk appears under `Quirks`) and the `Rules` hash updated.
1. Exercise a non-destructive read or lifecycle operation on a test host and verify healthy completion in `nico-api` logs.
