# Configure Firmware Versions

NICo needs a site-specific definition of acceptable firmware before it can
detect drift or choose an upgrade target. Host firmware and DPU NIC firmware
use different configuration models. Rack and component updates use a target
supplied by the request or selected by their backend.

The firmware catalog answers **what firmware NICo recognizes and should
install**. Start there: define host firmware through the
[Host Firmware Config API](api:PUT/v2/org/:org/nico/firmware-config/host)
or legacy metadata. Later sections cover DPU baselines and the site controls
that determine **when NICo looks for work** and **how much work it may start**.

## Host firmware catalog

Each host firmware definition is associated with a BMC vendor and host model.
The definition can come from the Host Firmware Config API, a legacy
`metadata.toml` file, or the static `host_models` configuration. NICo merges
these sources into one effective catalog.

During site exploration, Redfish reports the BMC vendor and host model. NICo
uses that pair to select the corresponding definition from the catalog. A
definition can contain several components, such as BMC, UEFI, CPLD, HGX BMC,
GPU, NIC, or CX7 firmware.

A definition contains model-level settings and one or more component entries:

| Setting | Scope | Meaning |
|---|---|---|
| `vendor` | Model | BMC vendor to which the definition applies. |
| `model` | Model | Host model to which the definition applies. Together, `vendor` and `model` identify the definition. |
| `components` | Model | Groups the component definitions, keyed by component type. |
| `ordering` | Model | Lists the components in the order NICo should update them. In legacy TOML, each entry is a component key, such as `bmc` or `drive-<model>`; the API takes a component type, such as `BMC`, or a `type` and `driveModel` object, which a drive needs. |
| `explicit_start_needed` | Model | When enabled, drift alone does not start the update. |
| `type` | Component | Identifies the component as BMC, UEFI, CEC, NIC, CPLD, HGX BMC, GPU, CX7, a combined BMC and UEFI package, or the firmware of one drive model. In legacy TOML, the type is the key below `components`, and a drive is keyed `drive-<model>`. The API names a drive with type `Drive` and a separate `driveModel`. |
| `current_version_reported_as` | Component | Regular expression used to find the component in the firmware inventory reported by the BMC. The API derives this matcher from the vendor, model, and component type; for a drive it is `^Drive_<driveModel>_`, with the model's regex characters escaped. |
| `preingest_upgrade_when_below` | Component | Sets the threshold for pre-ingestion firmware work. A lower reported version triggers an update when global automatic updates are enabled. |
| `version_format` | Component | Optional. Selects how NICo orders the component's version strings when it compares a reported version with `preingest_upgrade_when_below`. The only accepted value is `vbios`. When omitted, NICo uses the generic ordering. Can be set only in a legacy `metadata.toml` or in `host_models`; the API does not expose it. |
| `known_firmware` | Component | Lists the versions NICo can install and the artifacts used to install them. |
| `version` | Firmware version | Version string NICo expects the firmware inventory to report after installation. |
| `default` | Firmware version | Marks the desired version used for drift detection after ingestion. |
| `preingestion_exclusive_config` | Firmware version | Marks a version for use during pre-ingestion without making it the steady-state default. |
| `files` | Firmware version | Structured list of firmware artifacts. Each entry sets a nonblank filename or URL; the URL takes precedence when both are set. For Redfish updates, the URL path must end in a filename. NICo uses that name for the cached artifact. The Host Firmware Config API calls its corresponding list `artifacts`. Refer to [Artifact digests](#artifact-digests) for the different static TOML and API digest requirements. |
| `install_only_specified` | Firmware version | Tells Redfish to install only the component identified by the firmware definition when the package contains multiple components. |
| `power_drains_needed` | Firmware version | Number of full power-drain cycles required to activate the firmware after installation. |
| `pre_update_resets` | Firmware version | Requests the platform-specific reset sequence before NICo starts a Redfish installation. Scout and Core-local script installations skip it. |
| `script` | Firmware version | Legacy path that hands the update to a local script instead of using the normal Redfish upload path. |
| `scout` | Firmware version | Names the Scout upgrade script by URL, with its timeouts. Without `scout.script.url`, NICo uses the script packaged in its image. The API exposes it as `upgradeScript`. Refer to [Scout script by URL](#scout-script-by-url). |

`current_version_reported_as` is matched against firmware inventory entry
identifiers, not against version strings. For example,
`^Installed-.*__iDRAC.` selects the iDRAC entry from a Dell Redfish firmware
inventory. NICo then reads the installed version from that matching entry.

Legacy metadata also accepts the older artifact fields `filename`, `filenames`,
`url`, and `checksum`; new API entries use URL-based `artifacts`. The data model
still parses `mandatory_upgrade_from_priority`, but the current upgrade workflow
does not use it as a firmware-policy control, so it is not listed as an active
setting here.

### Version format

By default, NICo splits a version string into parts and orders numeric parts as
decimal numbers. This ordering is wrong for a version whose fields are
hexadecimal. For example, it orders `97.10.64.00.0C` above `97.10.7E.00.03`.

Set `version_format = "vbios"` on a component that reports an NVIDIA GPU VBIOS
version. NICo then requires both the reported version and
`preingest_upgrade_when_below` to be five dot-separated fields of two
hexadecimal digits each, and orders them field by field as bytes. Upper-case
and lower-case digits are equal.

Set the format in the component's legacy `metadata.toml` entry or in the
static `host_models` configuration. The Host Firmware Config API does not
expose this setting.

```toml
[components.gpu]
current_version_reported_as = "^ExpBoard_1$"
preingest_upgrade_when_below = "97.10.7E.00.03"
version_format = "vbios"
```

- `version_format` is optional and has no default value. Any value other than
  `vbios` is a configuration error: in `host_models`, `nico-api` does not
  start, and NICo ignores a `metadata.toml` that contains it.
- NICo rejects a `preingest_upgrade_when_below` that does not match the
  component's format when it loads the configuration. In `host_models`,
  `nico-api` does not start. For a `metadata.toml`, NICo checks each component
  after it merges the file into the catalog; on a mismatch, it logs an error
  and ignores the whole file.
- NICo does not check a `preingest_upgrade_when_below` set through the Host
  Firmware Config API against the format when it stores the value.
- If the reported version or `preingest_upgrade_when_below` does not match
  the format, NICo logs a warning and marks the component as unchecked. With
  automatic updates enabled, the initial check waits for one refreshed
  exploration report. If the component still cannot be checked and no other
  checked component is below its minimum, firmware pre-ingestion completes
  without enforcing this component's minimum.
- The setting applies to the pre-ingestion threshold only. The machine
  controller ignores it: after ingestion, it starts an update when the
  reported version differs from the default version.

### Scout script by URL

A firmware version can name the script Scout runs instead of using the script
packaged in NICo. In a legacy `metadata.toml` or in `host_models`, set
`scout.script`:

```toml
[[components.cx7.known_firmware]]
version = "28.47.2682"
default = true

[components.cx7.known_firmware.scout]
execution_timeout_seconds = 7200
artifact_download_timeout_seconds = 600

[components.cx7.known_firmware.scout.script]
url = "https://<script-repository>/cx7/upgrade.sh"
sha256 = "<64 hexadecimal characters>"
```

- Scout downloads the script directly from `url` and checks it against
  `sha256`, so the URL must be reachable from the discovery environment without
  credentials.
- `url` must use HTTPS and end in a file name, such as `.../upgrade.sh`; Scout
  saves the script under that name. `sha256` must be the script's
  64-character hexadecimal digest, in uppercase or lowercase, and both timeouts must be
  non-zero. NICo skips a `metadata.toml` that breaks these rules and logs
  `Failed to merge firmware metadata`; in `host_models`, the NICo configuration
  fails to load.
- `execution_timeout_seconds` and `artifact_download_timeout_seconds` apply only
  to a script named by URL. A packaged script uses the timeouts in its own
  `metadata.toml`.
- Scout downloads every script with a fixed 30-second timeout, including
  retries. `artifact_download_timeout_seconds` does not change this timeout.
  A script download that exceeds 30 seconds fails the firmware upgrade.
- Without `script.url`, NICo uses its packaged script, then the legacy and
  Redfish routes described in
  [Installation route](host-firmware.md#installation-route). A
  `script.filename`, written for NICo releases before 2.0, is accepted and
  ignored.
- Through the API, set the version's `upgradeScript` with `url`, `sha256`,
  `executionTimeoutSeconds`, and `artifactDownloadTimeoutSeconds`. The same
  rules apply, except that the REST API accepts `sha256` only in lowercase. An
  invalid script rejects the request. Re-sending a version replaces it, so a
  request that omits `upgradeScript` removes a stored script; for a drive
  version without a packaged script, that request is rejected instead. A Site
  whose Core or Site Agent predates `upgradeScript` drops it without an error:
  a non-drive version is stored without its script, as the response shows.

### Scout Script Execution Limits

Scout script supervision and retained-input recovery are unreleased and require Scout builds containing [the script supervision implementation](https://github.com/dsx-ai-factory/infra-controller/pull/8841). Verify the deployed Scout image's build revision and install matching Scout/helper binaries. Older Scout builds do not provide this contract. Both packaged and URL-named scripts follow the [Scout script execution contract](host-firmware.md#scout-script-execution).

Size script output and `execution_timeout_seconds` for the vendor workflow. The execution deadline includes helper startup, script execution, descendants, and output collection. Each output stream is capped at 1 MiB; exceeding a cap requests termination, including during an update. Cleanup and result delivery can add up to 5 seconds each.

Core separately waits for 30 seconds of script download, plus `execution_timeout_seconds`, plus one `artifact_download_timeout_seconds` allowance per file artifact, plus 30 minutes of slack. The total is capped at 5 hours. Core can therefore time out before a long-running script finishes; the Scout deadline does not extend Core's cap.

Refer to [Scout Script Recovery](host-firmware.md#scout-script-recovery) for retained inputs, cooperative hardware exclusion, and process/hardware reconciliation requirements. A cleanup diagnostic does not authorize replay, and a lost Core success report has a separate [delivery limitation](https://github.com/dsx-ai-factory/infra-controller/issues/8840).

### Minimum and default versions

The pre-ingestion minimum is an upgrade trigger, not the upgrade target. When a
host is below the minimum and global automatic updates are enabled, NICo
normally installs the version marked as the default. A firmware version can
instead set `preingestion_exclusive_config = true` when the platform needs a
different target during ingestion.

For example, assume the BMC minimum is `7.00.00.00` and the default is
`7.10.30.00`:

| Reported version | Result |
|---|---|
| `6.50.00.00` | Below the minimum. With automatic updates enabled, NICo updates the BMC during pre-ingestion, using `7.10.30.00` as the target. |
| `7.05.00.00` | Meets the minimum, so ingestion can continue. After ingestion it is still drifted from `7.10.30.00`. |
| `7.10.30.00` | Meets the minimum and matches the desired version. No firmware update is needed. |

Refer to [Pre-ingestion Firmware Updates](pre-ingestion.md) for minimum-version enforcement
and [Managed Host Firmware Updates](host-firmware.md) for post-ingestion drift handling.

### Configure host firmware through the API

The current way to configure host firmware is the
[Create or Update Host Firmware Config](api:PUT/v2/org/:org/nico/firmware-config/host)
operation:

```text
PUT /v2/org/:org/nico/firmware-config/host
```

The request is site-scoped and keyed by `(vendor, model)`. NICo stores the
configuration in `host_firmware_config` and uses it on subsequent discovery,
pre-ingestion, drift detection, and upgrade passes. This allows a site to
change its firmware catalog without changing the NICo deployment or placing
metadata files on the Core filesystem.

The endpoint requires Provider Admin authorization. The following request
defines one BMC version for a Dell PowerEdge R760:

```bash
curl -X PUT "https://<api-url>/v2/org/<org>/nico/firmware-config/host" \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{
    "siteId": "<site-id>",
    "vendor": "Dell",
    "model": "PowerEdge R760",
    "ordering": ["BMC"],
    "components": [
      {
        "type": "BMC",
        "preingestUpgradeWhenBelow": "7.00.00.00",
        "firmware": [
          {
            "version": "7.10.30.00",
            "default": true,
            "artifacts": [
              { "url": "https://<firmware-repository>/<artifact>" }
            ]
          }
        ]
      }
    ]
  }'
```

The request does not contain an inventory-matching regular expression. Core
derives that expression from its supported vendor, model, and component
mappings. The request is rejected when no mapping exists.

`PUT` is an upsert, not a complete replacement:

- The first request for a vendor and model must provide an ordering that
  contains every configured component.
- Each component must have exactly one default firmware version after the
  request is merged.
- Later requests can add components or firmware versions. Versions are merged
  by version string, and omitted components remain unchanged.
- Marking a new version as the default clears the previous default for that
  component.

#### Drive firmware through the API

A drive component has type `Drive` and names the drive's Redfish `Drive.Model`
in `driveModel`, as Site Explorer records it: without leading or trailing
whitespace, and at most 96 bytes. Each drive model is a separate component.
NICo finds a drive's version only when Site Explorer's
`explore_drive_firmware` setting is enabled; it is disabled by default.

In `ordering`, name a drive the same way, as an object with `type` and
`driveModel`; other components can stay bare types such as `"BMC"`. Each drive
model is its own entry, and the list must include every configured component.
Responses list each component without a drive model as its bare type. A Site
whose Core or Site Agent predates drive firmware rejects a `Drive` component
with HTTP 400, and the error reports an unknown or missing component type
rather than the drive. Because
`ordering` replaces the stored list while omitted components stay configured, a
request that adds a drive to an existing vendor and model must also name those
components; otherwise the request is rejected for the component left out.

The following request adds ET07 for the ST24000NM005H drives of a Lenovo
ThinkSystem HS350X V3, with the script Scout runs to install it. `vendor` is the
vendor the host's BMC reports: the HS350X V3 has an AMI BMC, so it is
`LenovoAMI`, not `Lenovo`.

```bash
curl -X PUT "https://<api-url>/v2/org/<org>/nico/firmware-config/host" \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{
    "siteId": "<site-id>",
    "vendor": "LenovoAMI",
    "model": "ThinkSystem HS350X V3",
    "ordering": [{ "type": "Drive", "driveModel": "ST24000NM005H" }],
    "components": [
      {
        "type": "Drive",
        "driveModel": "ST24000NM005H",
        "firmware": [
          {
            "version": "ET07",
            "default": true,
            "powerDrainsNeeded": 1,
            "artifacts": [
              {
                "url": "https://<firmware-repository>/et07.lod",
                "sha256": "<64 lowercase hexadecimal characters>"
              }
            ],
            "upgradeScript": {
              "url": "https://<script-repository>/scsi_drive_upgrade.sh",
              "sha256": "<64 lowercase hexadecimal characters>",
              "executionTimeoutSeconds": 3600,
              "artifactDownloadTimeoutSeconds": 600
            }
          }
        ]
      }
    ]
  }'
```

Drive firmware installs only through Scout, never through a BMC upload. Each
drive version needs an `upgradeScript`, unless NICo's image packages a script
for the host's vendor, model, and drive model; otherwise the request is
rejected. Scout verifies every artifact it downloads, so any version that
installs through Scout, drive or not, needs a `sha256` on each artifact. `preingestUpgradeWhenBelow` is rejected for a drive, because
pre-ingestion upgrades only through the BMC. Drive scripts carry the build
prerequisites, deadlines, and recovery limits in
[Scout Script Execution Limits](#scout-script-execution-limits).

#### Delete a runtime host firmware configuration

The
[Delete Host Firmware Config](api:DELETE/v2/org/:org/nico/firmware-config/host)
operation removes the runtime entry. If the same vendor and model also exists
in static or legacy metadata, that lower-priority definition becomes effective
again.

### Legacy `metadata.toml` configuration

Before the Host Firmware Config API was introduced, host firmware definitions
were deployed as `metadata.toml` files. This is the legacy configuration path.
It remains supported for existing deployments, but new host firmware
definitions should use the API.

`firmware_global.firmware_directory` points to a directory containing one
subdirectory per metadata entry. NICo looks for a file named `metadata.toml` in
each of those subdirectories. For example:

```text
/opt/nico/firmware/
`-- dell-r760-bmc-7.10.30/
    `-- metadata.toml
```

Each file describes one vendor and model and can define one or more firmware
components. The equivalent legacy definition for the API example above is:

```toml
vendor = "Dell"
model = "PowerEdge R760"
ordering = ["bmc"]

[components.bmc]
current_version_reported_as = "^Installed-.*__iDRAC."
preingest_upgrade_when_below = "7.00.00.00"

[[components.bmc.known_firmware]]
version = "7.10.30.00"
default = true

[[components.bmc.known_firmware.files]]
url = "https://<firmware-repository>/<artifact>"
sha256 = ""
```

This Redfish example uses an empty digest to match the API request above, which
omits it. Supply the artifact's SHA-256 digest to enable download verification.

NICo also supports host definitions embedded in the static `host_models`
configuration. This is the base catalog supplied with the NICo deployment and
uses the same firmware data model as `metadata.toml`.

NICo builds the effective host firmware catalog in this order:

| Applied | Source |
|---|---|
| First | Static `host_models` configuration. |
| Next | Legacy `metadata.toml` files under `firmware_global.firmware_directory`. |
| Last (highest precedence) | Runtime `host_firmware_config` entries created through the API. |

Higher-priority sources overlay matching vendor, model, and component entries;
they do not discard unrelated lower-priority entries. For example, if a
`metadata.toml` file defines BMC `7.00.00.00` as the default and an API request
adds BMC `7.10.30.00` as the default, both remain known versions, but
`7.10.30.00` becomes the effective target.

Use the CLI to inspect the effective default versions after all three sources
have been merged:

```bash
nico-admin-cli -a <core-api-url> firmware show
```

### ConnectX-7 InfiniBand Firmware

NICo v2.0 and later use Scout to update CX7 firmware on hosts reported with
vendor `Nvidia`, model `DGXH100`, and firmware inventory entries named
`CX7_<number>`.

To prepare the update:

1. Publish the NVIDIA-signed CX7 firmware artifact at an HTTPS URL that Scout can
   access from the discovery environment.

   Use the
   [DGX H100/H200 firmware guide](https://docs.nvidia.com/dgx/dgxh100-fw-update-guide/network-card-fw-update.html)
   to select an artifact compatible with every CX7 adapter in the host. The
   artifact's SHA-256 digest is required and must contain 64 lowercase
   hexadecimal characters. Scout uses it to verify the download. NICo does
   not require a particular repository path or filename.

1. Call the
   [Host Firmware Config API](#configure-host-firmware-through-the-api) with the
   following:

   - `vendor: Nvidia`
   - `model: DGXH100`
   - Component `type: Cx7`
   - `version: 28.47.2682`
   - `default: true`
   - `powerDrainsNeeded: 1`
   - One artifact containing the HTTPS `url`
   - `sha256`: the artifact's required 64-character lowercase SHA-256 digest
     for download verification

Use [Monitor and verify](host-firmware.md#monitor-and-verify). A host is updated
only when every `CX7_<number>` entry reports the target version, the host has
returned to `Ready` or `Assigned/Ready`, and its reprovisioning request is gone.

<Note>
**Legacy NICo installations:** If you are running a version of NICo prior to
2.0, the firmware container must also carry the CX7 upgrade script. NICo 2.0 and
later bundle the Scout script, so their firmware containers no longer need to
contain that script.
</Note>

Other host models require their own inventory mapping and Scout script. To add
support for another model:

- Follow the [contributing guide](https://github.com/dsx-ai-factory/infra-controller/blob/main/CONTRIBUTING.md).
- Add the catalog component regex for `FirmwareComponentType::Cx7` to the
  [host firmware inventory mappings](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/handlers/firmware.rs)
  for the model.
- Add the model's script and metadata under the
  [Scout firmware script assets](https://github.com/dsx-ai-factory/infra-controller/tree/main/pxe/scout-firmware-scripts).

The existing DGX H100 script might work on other servers, but it has not been
tested on them; validate it on the new platform before reusing it.

## DPU firmware

DPU firmware does not use the Host Firmware Config API. Its site configuration
has two related parts: an accepted-version list that triggers automatic work,
and a model catalog used to verify the result.

| Setting | Default | Meaning |
|---|---|---|
| `dpu_config.dpu_nic_firmware_initial_update_enabled` | `false` | Compatibility setting for initial DPU setup. The current state machine records it but does not use it to suppress BFB installation or verification. |
| `dpu_config.dpu_nic_firmware_reprovision_update_enabled` | `true` | Enables automatic DPU NIC drift selection in Machine Update Manager. Explicit DPU reprovisioning remains available when disabled. |
| `dpu_config.dpu_nic_firmware_update_versions` | Built-in BF2 and BF3 NIC versions | Accepted NIC versions used by the classic automatic drift detector. |
| `dpu_config.dpu_models` | Built-in BF2 and BF3 definitions | BMC, ERoT/CEC, NIC, and UEFI baselines associated with each DPU model. |
| `dpu_config.dpu_enable_secure_boot` | `false` | Allows classic reprovisioning to install the BFB through Redfish and enable secure boot when every attached DPU supports that path. Otherwise NICo uses UEFI HTTP network installation. |

### Automatic DPU NIC trigger

NICo checks the reported DPU NIC version against
`dpu_config.dpu_nic_firmware_update_versions`:

```toml
[dpu_config]
dpu_nic_firmware_update_versions = ["32.43.1014", "32.44.1030"]
```

This is an accepted-version list rather than a single default. A DPU reporting
either version in the example is considered compliant. A version outside the
list is drifted and, when DPU NIC updates are enabled, makes the DPU eligible
for reprovisioning. Allowing more than one version is useful during a staged
rollout where both the old and new versions must temporarily remain valid.

`dpu_nic_firmware_reprovision_update_enabled` enables this automatic drift
module. It does not prevent an operator from requesting DPU reprovisioning.

### Post-reprovision baseline

The `dpu_models` catalog describes the component versions expected after a
classic DPU reprovision. Entries are keyed by NICo's normalized DPU model,
currently `bluefield2` or `bluefield3`, and use the same firmware structures as
the static host catalog:

```toml
[dpu_config.dpu_models.bluefield3]
vendor = "Nvidia"
model = "Bluefield 3 SmartNIC Main Card"
ordering = ["bmc", "cec"]

[dpu_config.dpu_models.bluefield3.components.nic]
current_version_reported_as = "DPU_NIC"

[[dpu_config.dpu_models.bluefield3.components.nic.known_firmware]]
version = "32.44.1030"
default = true
```

The built-in catalog defines BMC, CEC/ERoT, NIC, and UEFI entries for each
model. The current reprovisioning verifier compares BMC, CEC/ERoT, and NIC. It
selects the last non-pre-ingestion-only known version for each component; in
normal configurations, keep one steady-state entry for each component.

NICo applies these versions by installing or booting the deployed BlueField
Bundle, not by uploading the `known_firmware` entries as independent packages.
The accepted NIC list, DPU model catalog, and firmware carried by `forge.bfb`
must therefore be updated together. For example, if the BFB installs NIC
version `32.44.1030`, that version must be accepted by
`dpu_nic_firmware_update_versions` and should be the NIC baseline in the
matching `dpu_models` entry.

Refer to [DPU firmware updates](dpu-firmware.md) for how NICo acts on this
configuration.

## Operational controls

The settings in this section are fields in NICo Core's site configuration. They
control automatic scheduling, execution, and delivery; they do not define
component target versions.

### Managed-machine scheduling

Machine Update Manager uses a shared ceiling for new automatic requests.
Refer to [Shared Host Capacity](../firmware-updates.md#shared-host-capacity)
for the calculation, legacy configuration precedence, and build requirements
for NIC accounting and transaction protections.

The following table lists Core field defaults; Helm can supply values as
described in the shared capacity policy:

| Setting | Default | Meaning |
|---|---|---|
| `machine_update_run_interval` | `300` | Seconds between Machine Update Manager passes. |
| `machine_updater.max_concurrent_machine_updates_absolute` | unset | Absolute input to the shared ceiling for new automatic requests. Legacy configuration can supply or reduce the effective value; refer to the shared capacity policy above. |
| `machine_updater.max_concurrent_machine_updates_percent` | unset | Percentage input to the shared ceiling for new automatic requests. Nonpositive values prevent new automatic requests; existing workflows continue. Refer to the shared capacity policy above. |
| `machine_updater.instance_autoreboot_period.start` | unset | Start of a one-time UTC window in which an assigned host may consume an existing update request without tenant approval. |
| `machine_updater.instance_autoreboot_period.end` | unset | End of that one-time UTC window. |

With no percentage limit configured, this example sets a ceiling of five hosts
for new automatic requests, unless a lower legacy limit applies. It also gives
assigned hosts a four-hour automatic reboot window:

```toml
machine_update_run_interval = 300

[machine_updater]
max_concurrent_machine_updates_absolute = 5
instance_autoreboot_period.start = "2026-08-15T01:00:00Z"
instance_autoreboot_period.end = "2026-08-15T05:00:00Z"
```

The autoreboot period is not the per-host firmware window used by models with
`explicit_start_needed`. Operators open that window through the managed-host
API. Refer to [Scheduling gates](host-firmware.md#scheduling-gates).

### Firmware execution

`firmware_global` controls host firmware execution and the separate
pre-ingestion manager:

| Setting | Core default | Meaning |
|---|---|---|
| `firmware_global.autoupdate` | `false` | Enables pre-ingestion upgrades and supplies the default automatic-update policy for managed hosts. A per-machine policy can override the managed-host default. |
| `firmware_global.run_interval` | `30s` | Target start-to-start interval for pre-ingestion manager passes. A pass that takes longer leaves no interval wait before the next attempt. |
| `firmware_global.max_uploads` | `4` | Shared limit for concurrent host firmware uploads. |
| `firmware_global.concurrency_limit` | `16` | Maximum number of pre-ingestion endpoint tasks running concurrently within one pass. This is separate from Machine Update Manager capacity for managed hosts. Use a positive value no greater than Tokio's semaphore maximum (`usize::MAX >> 3`). `0` blocks a nonempty pass and prevents later passes in that manager until restart; values above that maximum cause Core to panic when the pass starts. |
| `firmware_global.firmware_directory` | `/opt/nico/firmware`, otherwise `/opt/carbide/firmware` | Directory containing legacy metadata and local firmware artifacts. |
| `firmware_global.firmware_download_cache_directory` | `/mnt/persistence/fw/download-cache` | Writable cache for downloaded firmware artifacts. |
| `firmware_global.nic_firmware_delivery_mode` | `site_cache` | Policy for new NIC firmware operations: `site_cache` or `direct`. Requires [NIC admission support](#scout-nic-firmware-delivery) in the Core build. |
| `firmware_global.nic_firmware_cache_capacity_bytes` | `17179869184` (16 GiB) | Managed NIC cache budget, including partial files and active reservations. Accepts `1` to `1099511627776` (1 TiB), at least `downloads.max_download_bytes`. Changes require a Core restart. |
| `firmware_global.host_firmware_upgrade_retry_interval` | `60m` | Delay before the managed-host state machine retries a failed host firmware upgrade. |
| `firmware_global.instance_updates_manual_tagging` | `true` if field omitted from a present merged table; `false` if table absent | When `true`, automatic host candidate discovery requires top-level `Ready`. When `false`, discovery skips this state filter; `Ready` candidates still sort first. Other [scheduling gates](host-firmware.md#scheduling-gates) and [firmware-triggered reboot approval](host-firmware.md#assigned-hosts-need-reboot-approval) still apply. |
| `firmware_global.no_reset_retries` | `false` | Disables the normal retry handling for BMC reset failures during pre-ingestion and managed-host firmware work. |
| `firmware_global.max_firmware_upgrade_retries` | `5` | Number of retries after a failed firmware upgrade. It applies to an unassigned managed host in top-level `HostReprovision` and to each pre-ingestion endpoint. `0` means no retry. An assigned host has no stored retry count, so this value does not limit it. When the last retry fails, the managed host stays in `FailedFirmwareUpgrade` and the pre-ingestion endpoint moves to `Failed`. |
| `firmware_global.hgx_bmc_gpu_reboot_delay` | `30s` | Delay after a GPU reboot before NICo accesses the HGX BMC again. |
| `firmware_global.requires_manual_upgrade` | `false` | Adds a manually confirmed upgrade gate for MNNVL-capable hosts. |
| `firmware_global.max_concurrent_bfb_copies` | `10` | Maximum concurrent BFB copies performed by the pre-ingestion manager. |

A pass attempts all endpoints selected at its start; the concurrency limit does
not cap that selected set. Endpoint tasks can defer work or fail, and submitted
Redfish jobs, detached scripts, and BFB copies can continue after a task returns.

The defaults above apply to Core configuration. The chart's bundled base sets
`autoupdate = true`; the reference installation's site values set it to `false`.

Set `instance_updates_manual_tagging` explicitly. Core merges base configuration,
site configuration, and `CARBIDE_API_` overrides before applying defaults.
If the merged `firmware_global` table omits this field, its value is `true`;
if that table is absent, its value is `false`. A `[firmware_global.downloads]`
section also creates the parent table. The chart's bundled base configuration
includes `[firmware_global]`, so omitting `instance_updates_manual_tagging`
yields `true` with that base. `configFiles.nicoApiConfig` can replace the bundled
base configuration.

A staging configuration can make the policy explicit while leaving site-wide
automatic selection disabled:

```toml
[firmware_global]
autoupdate = false
run_interval = "30s"
max_uploads = 4
concurrency_limit = 16
host_firmware_upgrade_retry_interval = "60m"
instance_updates_manual_tagging = true
requires_manual_upgrade = false
max_concurrent_bfb_copies = 10
```

The legacy `host_enable_autoupdate` and `host_disable_autoupdate` fields do not
provide a reliable model allowlist. Use the
[per-machine automatic-update policy](host-firmware.md#enable-or-disable-one-host)
instead.

### Scout NIC firmware delivery

Scout's `mlx-firmware-supervisor` can download NIC firmware through Core's
cache or directly from the original source. These modes apply to operations
where Core supplies an expected SHA-256 digest for the image and every
configuration artifact. They require builds containing the
[Scout NIC delivery implementation](https://github.com/dsx-ai-factory/infra-controller/issues/6679).

The optional `firmware_global.nic_firmware_delivery_mode` setting defaults to
`site_cache` and accepts the following values:

- **`site_cache`**: The supervisor downloads through Core's authenticated HTTPS
  endpoint. Core fetches the original source into its local cache. Scout needs
  its configured Core origin, trusted CA, and host identity. Core must reach
  the original source without credentials.
- **`direct`**: The supervisor downloads anonymously from the original HTTP or
  HTTPS source, without sending Core credentials. The source must be reachable
  from the discovery environment without credentials.

Both modes require unauthenticated original HTTP or HTTPS sources without user
information, queries, fragments, or redirects. The supervisor stages every
required artifact and checks its digest before applying NIC configuration or
burning the image. Cache errors, authentication failures, and redirects never
switch `site_cache` to `direct`.

Core loads the setting at startup; changes require a restart, and invalid
values prevent startup. Unknown keys follow the
[shared configuration loading policy](#firmware-downloads), including its
`deny_unknown_fields` option. A Core build needs
[production baseline admission](https://github.com/dsx-ai-factory/infra-controller/issues/6680)
before this site policy can be copied into new operations. Changing delivery
alone does not start an update or change a saved operation. A saved operation
without a mode uses `direct`, independently of the site's `site_cache` default.
Legacy Scout scripts, Scout DPA provisioning firmware, and DPU BFB updates do
not use this policy.

The `site_cache` mode reuses Scout's Core client settings, including TLS
identity, node-auth JWTs, proxy, DNS, and management VRF handling. The Core
address must be a verified HTTPS origin without a path prefix, user
information, query, or fragment. Scout resolves CA, client-certificate, and
private-key paths to absolute UTF-8 paths of at most 4,096 bytes each before
submission. Invalid local transport
settings prevent submission and produce a local configuration delivery error.
Core serves only the artifacts named by the authenticated host's current saved
NIC operation. Core credentials stay at that configured origin.

Accepted work keeps its submitted transport settings after Scout exits;
reconnecting does not replace them. Those settings and identity paths are not
saved in the operation journal. Refer to the
[supervised delivery contract](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/libmlx/README.md#supervised-firmware-operations)
for the detailed transport and recovery contract.

Each artifact has a 30-minute client network deadline. For `site_cache`, that
budget covers cache readiness, authentication, retries, and the complete
response. Artifact-level transport failures get at most three retries, after
one, two, and four seconds. HTTP `202`, `502`, and `503` responses wait for
`Retry-After`, clamped to one through 30 seconds, within the same deadline.
Other statuses, including `401`, `403`, and `404`, fail immediately. Scout's
existing connector retries also remain within that deadline. The `direct` mode
has no artifact transfer retries. Neither deadline interrupts a filesystem
write already in progress; blocked storage can keep staging running longer.

Core's [download limits](#firmware-downloads) also apply to a `site_cache`
origin fetch. The default HTTP size limit is 4 GiB. The firmware supervisor
accepts at most 16 GiB per artifact in either mode. Each active cache
transfer reserves `downloads.max_download_bytes` against
`nic_firmware_cache_capacity_bytes`.

For `site_cache`, Core sends `Retry-After: 5` with each of the following responses.

| Response | What Core is waiting for or reporting |
| --- | --- |
| `202` | The shared download workers are busy, all 32 cache reader leases are in use, a transfer is in progress, or a replacement is waiting for readers of the old file. This can apply to a cached image or configuration artifact. |
| `502` | A cache I/O operation failed, or an origin transfer failed, including a mismatch with the expected checksum. Core discards a bad download and reports the recorded transfer failure once on a later admitted poll. |
| `503` | All 32 route request slots are occupied, the cache is full, the saved operation state is invalid or unavailable, its database transaction times out or fails to release the retention lock, or Core is shutting down. Full request slots can reject a request before Core checks the saved operation. Open response bodies hold their request slots until completion, read error or disconnect. |

**Builds with [the NIC firmware cache reader change][cache-reader]** can also
return `202` when the authorized request is ready to hand off its snapshot
but the blocking worker has not started. That GET starts no download. Its
preparation can keep the request slot until Core reaps the worker. A cached
file that fails its checksum also returns `202` after Core removes its
pathname or finds it already gone or replaced. A cleanup error returns
`502`. On the next poll Core checks
the saved operation again. If it still authorizes the artifact, Core uses
the digests retained by NIC operations outside `Failed` to reserve space
for a replacement. A completed check that denies the artifact returns `404`
and the supervisor stops polling. Before this cache reader change, Core can
reserve a replacement in the request that finds the corrupt file or return
`502` if a reader holds it.

To identify the serving build, check the `git_sha` for `carbide-api` in
the [`nico-admin-cli version` output][version-command]. During a rolling update this
identifies only the responding replica. Use each replica's build record if
its commit is unavailable, and check whether the build includes the linked
change. A cold fill or repeated retries can exhaust the supervisor's deadline
before it applies the configuration or burns the image. An accepted Core
transfer can finish after the host's HTTP request ends. A later authorized
request can use the verified file while it remains cached.

[cache-reader]: https://github.com/dsx-ai-factory/infra-controller/pull/9513
[version-command]: https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/manuals/nico-admin-cli/commands/version/version.md

Each Core process needs its own `firmware_global.firmware_download_cache_directory`;
sharing one between processes is unsupported. Managed NIC content uses its
`digest-v1` namespace and the cache budget listed above. Retained NIC operations
outside `Failed` and active readers protect their artifacts from eviction.
Verified content already present remains readable after a budget reduction,
while new transfers need free capacity. Legacy URL
cache files are outside that budget. Eviction can remove later offline access.
The default Helm chart uses per-pod `emptyDir` storage, so replacing the Core
pod also removes its cache. Refer to the
[managed cache contract](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/firmware/README.md#managed-artifact-cache)
for ownership and retention.

On builds with [the cache reader change][cache-reader], repeated `502` responses
for the same digest on the same Core replica can mean the cached file stays
unreadable. Check that replica's logs for `NIC firmware artifact cache I/O failed`
and the underlying error. Fix any volume or read-permission problem first.
If the file remains unreadable, confirm that Core can fetch the bytes
matching the saved operation's SHA-256 from its original source.

- **Default Helm cache (`emptyDir`).** Follow the Site's maintenance procedure
  to replace the affected Core pod. Replacing the pod clears its entire cache.
- **Persistent cache volume.** If you can access the volume while Core is
  stopped, follow the Site's maintenance procedure to stop the owning Core
  process and wait for its cache work to drain. Keep the owner stopped while
  you move only `digest-v1/<lowercase SHA-256>` from the configured cache
  directory to a location outside `digest-v1`. Start Core after the move.

In either case, a later request that the host's saved operation still
authorizes can fetch and verify the replacement.

Use matching Core, Scout, and supervisor builds before enabling `site_cache`
operations. Scout advertises code support; that does not certify its transport
configuration. While earlier hardware work is pending, Core returns a no-op
before checking Scout capability. Otherwise, Core rejects unsupported Scout
control polls with `FAILED_PRECONDITION`, preserving saved progress. The `Reobserving` and
`RestoringLockdown` recovery phases remain available. Refer to
[NIC Firmware Recovery](../../architecture/state_machines/managedhost.md#nic-firmware-recovery)
and [Scout's integration boundary](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/scout/README.md#supervised-nic-firmware-updates).
Downgrading while saved `site_cache` operations or journals remain is
unsupported. These delivery checks do not qualify deployed transfers, storage,
or hardware; refer to
[release and operator qualification](https://github.com/dsx-ai-factory/infra-controller/issues/6688).

### Firmware downloads

These settings are planned for NICo v2.4. They require a Core build containing
the [download-limit implementation](https://github.com/dsx-ai-factory/infra-controller/issues/7679),
with this reference tracked in the
[documentation companion](https://github.com/dsx-ai-factory/infra-controller/issues/7709).
Earlier builds do not enforce these limits.

The optional `[firmware_global.downloads]` section limits URL artifacts fetched
by Core for managed-host Redfish upgrades, non-BFB pre-ingestion upgrades, and
[`site_cache` NIC origin fetches](#scout-nic-firmware-delivery). These paths and
NIC cache checks share one worker pool per Core process. Scout scripts, Scout
DPA provisioning firmware, `direct` NIC delivery, Core-local scripts,
filename-only artifacts, and BFB delivery bypass this downloader.

Omit the section or individual fields to use their defaults. This also applies
to existing configurations: with defaults, HTTP responses over 4 GiB fail, and
HTTP requests have a 1,800-second total deadline. Core validates the settings at
startup; changes require a Core restart.

The following table lists the download settings and their inclusive ranges:

| Setting | Default | Accepted range | Meaning |
|---|---|---|---|
| `max_concurrent_downloads` | `4` | `1` to `16` | Downloads and cache checks that can run concurrently in each Core process. |
| `max_download_bytes` | `4294967296` (4 GiB) | `1` to `17179869184` (16 GiB) | Maximum bytes in one HTTP response body, counted while streaming regardless of `Content-Length`. |
| `connect_timeout_seconds` | `30` | `1` to `300` | Seconds allowed to establish an HTTP connection. |
| `read_timeout_seconds` | `60` | `1` to `600` | Seconds allowed to receive the final response headers, then the idle time allowed between body reads. |
| `request_timeout_seconds` | `1800` | `1` to `7200` | Seconds from request start through response-body completion, even while reads make progress. |

All values are positive integers; write timeouts as seconds, not duration
strings such as `"30s"`. Both `connect_timeout_seconds` and
`read_timeout_seconds` must be less than or equal to `request_timeout_seconds`.
Core rejects invalid values at startup instead of disabling the limit.

The read timer starts with the request and runs through receipt of final response
headers, including connection establishment. It then resets after each body
read makes progress. Whichever active timer expires first ends the HTTP attempt.
Time spent writing received bytes counts toward the total request deadline, but
the deadline cannot interrupt a filesystem operation. A blocked filesystem can
keep the download in progress and retain its worker slot beyond that deadline.

Unknown or misspelled keys produce a warning and are ignored; an omitted setting
keeps its default. Set top-level `deny_unknown_fields = true` to reject unknown
keys at startup. Refer to the
[NICo API configuration reference](https://github.com/dsx-ai-factory/infra-controller/blob/main/crates/api-core/src/cfg/README.md)
for this shared loading policy.

The following example explicitly sets all download defaults:

```toml
[firmware_global.downloads]
max_concurrent_downloads = 4
max_download_bytes = 4294967296
connect_timeout_seconds = 30
read_timeout_seconds = 60
request_timeout_seconds = 1800
```

Use site TOML for these settings. Site configuration overrides base
configuration; `CARBIDE_API_` environment configuration takes precedence over
both. For Helm deployments, add the section to the existing
`nico-api.siteConfig.nicoApiSiteConfig` TOML with `nico-api.siteConfig.enabled`
enabled. Keep the rest of the TOML: replacing this Helm string replaces its
entire contents. The chart does not set download limits, so Core's defaults
apply when omitted. Changing this site configuration through Helm rolls the
Core pods, applying the restart-required settings.

Active HTTP downloads can hold up to 16 GiB of partial files per Core process at
the defaults, or 256 GiB at the hard maxima. Retained cache and `file://` URL
copies require additional storage. Choose limits for your artifact sizes,
source performance, and available cache storage; these are not measured site
capacity guarantees.

When all download workers are busy, legacy managed-host and pre-ingestion
checks return immediately without queuing a waiter or consuming a recorded
failure. They retry on their next controller iteration, even for a cached
artifact. These paths log
"Firmware download workers are busy; deferring artifact check". A download
worker remains occupied until verification and cleanup finish, even after the
requesting controller iteration stops waiting. HTTP deadlines do not
bound local copying, checksum verification, or cleanup.

An HTTP timeout, size-limit violation, or transfer error prevents publication of
the partial file. Managed-host Redfish upgrades enter `FailedFirmwareUpgrade`
and follow the [firmware execution retry policy](host-firmware.md#firmware-execution-failures),
including `firmware_global.host_firmware_upgrade_retry_interval` and the
applicable retry budget. Pre-ingestion logs a warning and retries on
[later passes](pre-ingestion.md#failures-and-retries); a download failure does
not use the `firmware_global.max_firmware_upgrade_retries` budget. Retries download from the
start rather than resume. The
`carbide_firmware_download_duration_seconds_count` metric records finished
attempts by `outcome`; HTTP deadlines appear as `fetch` or `transfer` failures.

Download limits are separate from firmware upload limits, BFB copy limits, and
firmware execution concurrency. They do not limit retained legacy cache
storage; the separate NIC cache budget includes its retained content and active
reservations.

#### Artifact digests

Static TOML `files[]` entries require a `sha256` string, but the parser does not
validate its digest format. Omitting the string causes NICo to skip an invalid
`metadata.toml` with a `Failed to merge firmware metadata` log; in `host_models`,
the configuration fails to load. For Scout-installed artifacts, supply the
matching 64 lowercase hexadecimal characters without surrounding whitespace.
Core passes that static string unchanged to Scout, which checks every artifact
after downloading it and fails the update on a mismatch. This differs from the
separately normalized [Scout script digest](#scout-script-by-url).

The Host Firmware Config REST API makes an artifact's `sha256` optional except
when Scout installs the version. When supplied, it must contain exactly 64
lowercase hexadecimal characters without surrounding whitespace.

Core's legacy downloader handles structured URL artifacts for managed-host
Redfish and non-BFB pre-ingestion updates. It trims and lowercases the digest,
accepts an empty digest, and verifies a supplied digest. In these Redfish paths,
filename-only artifacts bypass that downloader and receive an existence check
without digest verification. The top-level legacy `url` and optional `checksum`
fields are used by pre-ingestion; managed-host Redfish instead uses `files[]` or
a local filename. Pre-ingestion BFB `SimpleUpdate` also bypasses this downloader.
Within this downloader, `file://` URL artifacts share worker capacity but do not
use the HTTP size or timeout limits.

Scout NIC firmware delivery requires valid digests for every artifact in both
[`site_cache` and `direct` modes](#scout-nic-firmware-delivery).

## Roll out a new baseline

Treat a baseline change as a site-wide rollout, even when the first update is a
canary:

1. Update the canonical configuration source. Do not maintain a second live
   version table in this guide or a site runbook.
1. Make every referenced host artifact available. For DPU firmware, update the
   BFB, accepted NIC versions, and `dpu_models` together.
1. Check host component ordering, defaults, pre-ingestion thresholds, and
   inventory matchers. Then inspect the merged host catalog with `firmware
   show`.
1. Configure a nonzero shared capacity, explicit-start windows, and assigned-host
   approval policy. Keep site-wide automatic selection disabled while validating
   one host through a per-machine host policy or an explicit DPU reprovisioning
   request.
1. After verification, enable the intended site-wide automatic policy.
1. Monitor the applicable workflow until inventory reports the configured
   versions and the host has returned to service.

Changing a pre-ingestion threshold while `firmware_global.autoupdate` is enabled
can affect every matching endpoint on the next pre-ingestion pass. Validate the
catalog and artifact availability before applying that change.

## Rack and component firmware

Rack and component firmware do not use either of the configuration models
above. Their target version comes from the update request or from the default
selected by the rack or component backend. Refer to
[Rack and Tray Firmware Updates](rack-component-firmware.md).

### Rack profile firmware object

A rack profile can specify one firmware-object JSON document to use as the
default input for automatic rack firmware and switch NVOS updates. Follow the
[canary-to-production rollout](rack-component-firmware.md#roll-out-an-sot-from-canary-to-production)
when promoting this default alongside on-demand updates of existing racks.

For example, configure a rack profile as follows:

```toml
[rack_profiles.NVL72]
product_family = "gb200"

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

When `firmware_object` is configured for a profile with switches, the SOT JSON
must contain an NVOS image whose firmware type matches `rack_hardware_class`.
NICo requests `prod` when `rack_hardware_class` is omitted. RMS records an
asynchronous update failure when the document does not contain the required
image. After all NVOS image jobs complete or fail, NICo uses RMS to verify or
restore the desired NVOS admin password on each selected switch before the rack
leaves the NVOS update phase. Without `firmware_object`, NICo skips both
automatic update phases. An explicit maintenance request can supply a firmware
object instead.
If no firmware object is available while a selected switch is in
`WaitingForNVOSUpgrade` for a reprovision request whose initiator is
`rack-{rack_id}`, the rack transitions to `Error` instead of skipping the NVOS
phase.

The `url` field identifies the document location. The optional `fetch_timeout`
field accepts duration strings such as `30s` and `60s` and defaults to `30s`.
Use seconds for this request timeout, although the parser accepts other
duration units such as milliseconds (`ms`), minutes (`m`), and hours (`h`).
The optional `access_token_credential` field names a credential that contains a
firmware artifact access token. Store the token by running
`nico-admin-cli credential firmware-access-token set`. NICo reads the credential
when compute-tray pre-ingestion starts and forwards the token to RMS. The rack
profile contains no secret. When the field is omitted, NICo sends the RMS
no-auth sentinel. The rack state-machine firmware path keeps its existing token
behavior.
