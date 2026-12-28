# Configuring BMC Drivers

Preview the drivers NICo selects for each explored BMC, apply site-local overrides, and choose the backend for migrated operations.

<Warning title="libredfish deprecation">

NICo v2.5 deprecates the `libredfish` backend. Starting with NICo v2.6, `bmc_backend` defaults to `"drivers"`. NICo v2.5 defaults to `"libredfish"`. A site can set `bmc_backend = "libredfish"` to keep the deprecated backend during the migration to the BMC Driver Platform. Once the migration is complete, NICo will remove `libredfish` and the temporary `bmc_backend` configuration key.

An upgrade to NICo v2.6 switches a site to `"drivers"` only when no configuration layer sets `bmc_backend`. Preview driver selection before you switch to `"drivers"`. Before upgrading production, verify BMC connectivity and exercise affected operations, such as reading the host power state, in a test deployment with `bmc_backend = "drivers"`. For hardware qualification, refer to [Adding Support for New Hardware](../development/new_hardware_support.md).

</Warning>

## Overview

Two top-level `nico-api` configuration keys control the BMC Driver Platform:

| Key | Type | Default | Description |
| :-- | :--- | :------ | :---------- |
| `bmc_backend` | `BmcBackend` (`"drivers"` or `"libredfish"`) | `"drivers"` | Selects the client for migrated operations. |
| `bmc_driver_rules` | Array of rule tables | `[]` | Overrides compiled driver selections or adds quirks for matching BMCs. |

`nico-api` reads both settings at startup. Restart it after changing either setting. Invalid rules prevent startup even when `bmc_backend = "libredfish"`.

Switching backends does not update either library. If new BIOS or BMC firmware requires a library fix, refer to [Getting Redfish Library Fixes into NICo](../development/new_hardware_support.md#getting-redfish-library-fixes-into-nico).

### Configuration Layering and Precedence

`nico-api` merges configuration sources in the following order (later sources win):

1. Base configuration TOML file (`--config-path`).
1. Optional site TOML file (`--site-config-path`). In the NICo Helm chart, `nico-api.siteConfig.nicoApiSiteConfig` supplies the contents of this file as the site TOML layer.
1. Environment variables prefixed with `CARBIDE_API_` (for example, `CARBIDE_API_BMC_BACKEND=drivers`).

If a later layer defines `bmc_driver_rules`, that list replaces any `bmc_driver_rules` list defined in an earlier layer.

## Previewing Driver Selection Before Switching

Preview driver selection before you switch to `"drivers"`. Apply proposed `[[bmc_driver_rules]]` entries while `bmc_backend` still resolves to `"libredfish"`, restart `nico-api`, and preview **every affected endpoint plus representative nonmatches**. The preview uses the latest stored report and the combined rules. Before upgrading production, verify BMC connectivity and exercise affected operations, such as reading the host power state, in a test deployment with `bmc_backend = "drivers"`.

Run [`nico-admin-cli site-explorer drivers`](https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/site-explorer/site-explorer-drivers.md) against an explored BMC IP address:

```bash
nico-admin-cli site-explorer drivers 192.0.2.10
```

For machine-readable output, pass `--format json` (or `yaml` or `csv`) before the subcommand:

```bash
nico-admin-cli --format json site-explorer drivers 192.0.2.10
```

- **Default:** The table lists `Capability`, `Driver`, and `Rule`. An empty `Rule` cell indicates the compiled default. Below it, `Quirks` lists active flags or `none`, `Rules` gives the BLAKE3 rule-set hash, and `Identity` shows the projected `PlatformIdentity` as JSON.
- **JSON and YAML:** `selection` contains `drivers`, `matched_rules`, `quirks`, and `hash`. Use the separate `identity` object to choose matcher values.
- **CSV:** Only the capability table appears. Do not use CSV to check quirks or identity.

If no explored endpoint exists, the API returns `NotFound`. If the report lacks `service_root`, the default output explains that selection must wait for exploration. JSON and YAML return `null` for both `selection` and `identity`; CSV has no capability rows. Wait for a successful exploration and repeat the preview.

## Enabling the BMC Driver Platform

### Prerequisites and Behavioral Differences

**Exploration.** Ordinary driver connections require an explored endpoint whose stored `EndpointExplorationReport` includes `service_root`. Initial account operations can select drivers from the live service root. Without an identifying report, Site Explorer can still use plain Redfish for certain power operations, BMC resets, and Viking BIOS NVRAM clearance. Success on those paths does not prove that ordinary driver connections work.

**Proxy routing.** With `[bmc_proxy]` enabled, the routed pool uses `nico-bmc-proxy` for stored-credential traffic. Verify that each target BMC uses HTTPS port `443`. The site-level `bmc_proxy.enabled` switch has no per-BMC exclusion list.

If a BMC does not advertise Redfish `SessionService`, `GetBmcCredentials` returns gRPC `FailedPrecondition` by default. The internal error is `NoSessionService`. The top-level `allow_bmc_basic_auth_fallback` setting defaults to `false`. Setting it to `true` allows the proxy to send stored credentials using HTTP Basic authentication instead of a session token for these BMCs. If site policy forbids that fallback, use BMCs with session support or keep site-wide proxy routing disabled.

Initial credential setup and component-manager compute-tray operations use explicit credentials and bypass `nico-bmc-proxy`. IPMI fallbacks also bypass it under either backend. Verify direct connectivity for these operations.

**Coverage.** `bmc_backend` selects the backend for migrated server operations, including the initial anonymous Service Root probe. Full inventory collection uses `nv-redfish` with either setting. In NICo v2.5, the standalone `ProbeBmcVendor` call uses `libredfish` with either setting. Direct utilities such as `nico-admin-cli redfish` and operations that still use legacy clients also use `libredfish`. Test the affected operations in a deployment as well as on standalone hardware. Refer to [Validating Drivers Against a Live BMC with `bmc-validate`](../development/new_hardware_support.md#validating-drivers-against-a-live-bmc-with-bmc-validate).

### Site Configuration

Starting with NICo v2.6, `bmc_backend` resolves to `"drivers"` when no [configuration layer](#configuration-layering-and-precedence) sets it. To keep the deprecated `libredfish` backend, for example while previewing driver selection before upgrading to NICo v2.6, set `CARBIDE_API_BMC_BACKEND=libredfish` if your deployment uses that environment override. Otherwise, set `bmc_backend` at the top level of the **site TOML** (before any `[section]` table header):

```toml
# Top-level nico-api site TOML
bmc_backend = "libredfish"
```

To switch to the BMC Driver Platform, set `CARBIDE_API_BMC_BACKEND=drivers` if your deployment uses that environment override. Otherwise, set `bmc_backend = "drivers"` in the site TOML. You can also remove the setting from every configuration layer to use the NICo v2.6 default.

### Applying Configuration Changes

- **Helm deployments (chart-managed site ConfigMap):** With `nico-api.siteConfig.enabled: true` (the chart default), add the setting to the existing `nico-api.siteConfig.nicoApiSiteConfig` string. Preserve the site's pool definitions and other settings. Apply the updated release. Changing `siteConfig` changes the Deployment checksum and triggers a rollout.
- **Helm deployments (externally managed site ConfigMap):** With `nico-api.siteConfig.enabled: false`, update both `nico-api-site-config.toml` and `carbide-api-site-config.toml` in the mounted ConfigMap. Restart the `nico-api` Deployment manually if a reloader does not start the rollout. Refer to [Rollouts in Secrets Storage](secrets-storage.md#before-you-start).
- **Directly managed TOML:** Edit the file passed to `--site-config-path` and restart `nico-api`.

After rollout, repeat the preview and exercise the affected operations on test hardware. If the backend change fails, restore the previous effective `bmc_backend` value and restart `nico-api`. To roll back to `libredfish`, set `CARBIDE_API_BMC_BACKEND=libredfish` if your deployment uses that environment override. Otherwise, set `bmc_backend = "libredfish"` in the site TOML. Then inspect hardware state and any pending BMC operations separately—reverting the configuration setting does not roll back changes already sent to BMCs. If a rule prevents startup, correct or remove the rule first; changing only `bmc_backend` does not bypass rule validation.

## Overriding Driver Selection

Add one `[[bmc_driver_rules]]` table per override. Give it a unique `id` and at least one `selections` entry or `quirks` flag. All `matchers` must match. **Omitting** `matchers` **or using** `[]` **applies the rule to every BMC.**

Use `selections` to set a capability to `"unsupported"`, `"standard"` if available, or a [compiled driver ID](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-drivers/src/drivers.rs) for that capability. Use `quirks` to add [firmware flags](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/bmc-platform/src/quirk.rs) in `snake_case`.

Site rules outrank compiled rules for the capabilities they select. Site rules with `manager_mac_address` outrank those without it. Quirks from all matching rules accumulate. For the field list, pattern syntax, and an example that pins one BMC by MAC, refer to the [BmcDriverRule configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md#bmcdriverrule--bmc_driver_rules). For ties and defaults, refer to [Rule-Based Selection, Precedence, and Quirks](../architecture/redfish/bmc_driver_platform.md#rule-based-selection-precedence-and-quirks).

### Match Firmware Versions

Copy values from the preview's `identity`, not the raw Redfish response. Exploration removes build prefixes from some Lenovo and GB200 inventory versions. Version patterns apply only to `manager_firmware`, `system_bios_version`, and named firmware inventory entries.

`version_equal`, `version_at_least`, `version_below`, and `firmware_version_range` use `version-compare`, not SemVer. For example, `7.10` compares equal to `7.10.0`. Use `exact` when the spelling must match. `version_at_least` includes its bound, `version_below` excludes it, and a range includes both bounds. An unparseable device version does not match a version pattern.

### Example: Limit a Restart Workaround to One SKU

The compiled Lenovo SR675 V3 OVX rule already covers SKU `7D9RCTOLWW` with UEFI `7.10` and `BMC-Primary` `9.10`. Do not duplicate it. The example below uses a **fictional second SKU** to illustrate a site that has independently reproduced the same issue on that firmware combination. Replace the SKU only with a verified value.

```toml
[[bmc_driver_rules]]
id = "site-lenovo-force-restart-workaround"
matchers = [
  { field = "service_root_vendor", pattern = { kind = "exact_ascii_case_insensitive", value = "Lenovo" } },
  { field = "system_sku", pattern = { kind = "exact", value = "EXAMPLE-SKU" } },
  { field = { firmware_inventory = "UEFI" }, pattern = { kind = "version_equal", value = "7.10" } },
  { field = { firmware_inventory = "BMC-Primary" }, pattern = { kind = "version_equal", value = "9.10" } },
]
quirks = ["lenovo_force_restart_hangs"]
```

Preview the matching BMC and one outside the target SKU or firmware combination. Confirm that the affected BMC selects `lenovo-xcc-power` and lists `lenovo_force_restart_hangs` under `Quirks`. This rule does not change the `power` row's deciding rule. With this quirk, the XCC driver handles `ForceRestart` by powering off, waiting ten seconds, confirming the host is off, and powering on. If the host does not report `Off`, the driver returns a timeout.

### Troubleshooting Overrides

- **Startup fails:** Check for blank or duplicate IDs, empty rules, incompatible drivers, duplicate matchers, and invalid patterns. `one_of` requires unique nonempty values. Version bounds must parse and `minimum` must not exceed `maximum`. An unknown rule key causes a startup error with `deny_unknown_fields = true`; otherwise `nico-api` warns and ignores it.
- **Selection fails for one BMC:** Startup validation does not resolve every identity. For an ambiguity, narrow the tied rules named in the error. Reordering them does not break a tie.
- **No change after restart:** Check the effective configuration layers, rule-set hash, and projected identity. Confirm that the selected driver implements the quirk. A rule that adds only a quirk does not replace the driver.
