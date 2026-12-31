# Redfish Workflow

NICo uses [DMTF Redfish](https://www.dmtf.org/standards/redfish) to discover, provision, and monitor bare-metal hosts and their DPUs through BMC (Baseboard Management Controller) interfaces. This document traces the end-to-end workflow from initial DHCP discovery through ongoing monitoring.

For the overall NICo architecture and component responsibilities, refer to [Overview and components](overview.md). Site Explorer is a primary consumer of Redfish APIs.

<Warning title="libredfish deprecation">

NICo v2.5 deprecates the `libredfish` backend. Starting with NICo v2.6, `bmc_backend` defaults to `"drivers"`. NICo v2.5 defaults to `"libredfish"`. A site can set `bmc_backend = "libredfish"` to keep the deprecated backend during the migration to the BMC Driver Platform. Once the migration is complete, NICo will remove `libredfish` and the temporary `bmc_backend` configuration key.

An upgrade to NICo v2.6 switches a site to `"drivers"` only when no configuration layer sets `bmc_backend`. Preview driver selection before you switch to `"drivers"`. Before upgrading production, verify BMC connectivity and exercise affected operations, such as reading the host power state, in a test deployment with `bmc_backend = "drivers"`. For hardware qualification, refer to [Adding Support for New Hardware](../development/new_hardware_support.md).

</Warning>

For migration steps, refer to [Configuring BMC Drivers](../configuration/bmc-drivers.md).

## Workflow Summary

```text
DHCP Request (BMC)
  → NICo DHCP (Kea hook)
    → NICo Core (gRPC discover_dhcp)
      → Site Explorer probes Redfish endpoint
        → Authenticates, collects inventory
          → Pairs DPUs to hosts by matching serial numbers
            → Provisioning:
               1. Install the DPU OS:
                  - DPF-managed ingestion: DPF installs the OS
                  - Direct Redfish BFB: NICo sends the BFB to the DPU BMC
                  - iPXE: configure one-time UEFI HTTP boot and restart or power on the DPU to load carbide.efi
               2. Start dpu-agent on the DPU
               3. Apply host BIOS settings
               4. Put the selected boot interface first
               5. Restart the host when needed
            → Ongoing monitoring:
               - Firmware inventory (periodic)
               - Sensor collection (60s interval)
               - Prometheus metric export
```

## 1. DHCP Discovery

When a BMC on a NICo-managed physical network sends a DHCP request, the NICo
DHCP server (a Kea hook plugin) captures it and forwards the discovery
information to NICo Core. Site Explorer scans conventional `Underlay` BMC
interfaces and BMC-typed interfaces on the supported shared `HostInband`
topology; ordinary host data interfaces on HostInband are not Redfish targets.
Refer to [Shared HostInband for a Host BMC and Host OS](../provisioning/ip-and-network-configuration.md#15-shared-hostinband-for-a-host-bmc-and-host-os).

The Kea hook is implemented as a Rust library with C FFI bindings. When a DHCP packet arrives, the hook:

1. Extracts the MAC address, vendor class string, relay address, circuit ID, and remote ID from the DHCP packet
1. Builds a `Discovery` struct with these fields
1. Sends a gRPC `discover_dhcp()` request to NICo Core with the MAC and vendor string
1. Receives back a `Machine` response containing the network configuration (IP address, gateway, etc.) to return to the BMC

The vendor class string is parsed to identify the BMC type and capabilities. DHCP entries are tracked in the database by MAC address and associated with machine interfaces.

**Key files:**

- `crates/dhcp/src/discovery.rs` — `Discovery` struct and FFI entry points (`discovery_fetch_machine`)
- `crates/dhcp/src/machine.rs` — `Machine::try_fetch()` sends gRPC discovery request
- `crates/dhcp/src/vendor_class.rs` — Vendor class parsing and BMC type identification
- `crates/api-model/src/dhcp_entry.rs` — `DhcpEntry` database model

## 2. Redfish Endpoint Probing and Inventory

Once NICo learns a BMC's IP address from DHCP, Site Explorer probes and inventories the BMC using Redfish.

### Probing

Site Explorer first sends an anonymous `GET` to the Redfish service root (`/redfish/v1`). The service root supplies initial vendor and product information. After exploration, driver selection can also use the manager, system, chassis, and firmware inventory.

### Authentication

Initial credential setup uses explicit credentials directly against the BMC. For established endpoints, Site Explorer can use stored credentials or delegate authentication to `nico-bmc-proxy`. Refer to [Prerequisites and Behavioral Differences](../configuration/bmc-drivers.md#prerequisites-and-behavioral-differences).

### Inventory Collection

With an authenticated session, Site Explorer queries a comprehensive set of Redfish resources and produces an `EndpointExplorationReport` containing:

| Data Collected | Redfish Source | Purpose |
|---|---|---|
| System serial numbers | `GET /redfish/v1/Systems/{id}` | Machine identification |
| Chassis serial numbers | `GET /redfish/v1/Chassis/{id}` | Host inventory serial selection and fallback |
| Chassis Assembly members | `GET` on selected chassis's `Assembly` link | Host inventory serial selection |
| Network adapters + serials | `GET /redfish/v1/Chassis/{id}/NetworkAdapters` | DPU-host pairing |
| PCIe devices + serials | `GET /redfish/v1/Systems/{id}` (PCIeDevices) | DPU-host pairing |
| Manager info | `GET /redfish/v1/Managers/{id}` | BMC firmware version |
| Ethernet interfaces | `GET /redfish/v1/Managers/{id}/EthernetInterfaces` | BMC network info |
| Firmware versions | `GET /redfish/v1/UpdateService/FirmwareInventory` | Version tracking |
| Boot configuration | `GET /redfish/v1/Systems/{id}/BootOptions` | Boot order state |
| Power state | `GET /redfish/v1/Systems/{id}` (PowerState) | Current state |

The saved report retains serials on their source systems, chassis, and Assembly
members. For the host Expected Machine audit, `site_explorer.host_serial_rules`
selects a serial from that report. If no site rule yields a usable value, the
audit accepts the primary-system serial, the SKU, or the tray serial selected by
a built-in rule. If no built-in rule finds a tray serial, chassis serials are
also eligible. Assembly collection follows the chassis patterns from all
assembly rules. Refer to [Select the host inventory serial number](../provisioning/ingesting-hosts.md#select-the-host-inventory-serial-number)
for selectors, precedence, and rollout.

**Key files:**

- `crates/site-explorer/src/redfish.rs` — `RedfishClient::anonymous_service_root()` and `RedfishClient::nv_generate_exploration_report()` for automatic discovery, and `RedfishClient::probe_bmc_vendor()` for the standalone authenticated admin call
- `crates/site-explorer/src/bmc_endpoint_explorer.rs` — `BmcEndpointExplorer` (`resolve_redfish_vendor()` for automatic discovery, plus credential lookup and exploration)
- `crates/api-model/src/bmc_info.rs` — `BmcInfo` model (IP, port, MAC, firmware version)

## 3. DPU-Host Pairing

Once Site Explorer has explored both host BMCs and DPU BMCs, it matches them into host-DPU pairs using serial number correlation. This is the core logic that answers: "which DPU belongs to which host?"

### Matching Algorithm

Site Explorer combines PCIe and chassis inventory with configured DPU serials. Hosts with `dpu_policy = "ignore"` skip DPU matching.

**Step 1 — Build DPU serial number map:**
For each explored DPU endpoint, extract its pairing serial number and create a map: `DPU serial → explored endpoint`.

**Step 2 — Collect PCIe and chassis inventory:**
Collect devices from `system.pcie_devices` and chassis inventory. A BlueField chassis with a usable serial supplies its own identity; otherwise its network adapters supply the device serials. Trim whitespace, omit missing or blank serials, and deduplicate devices across both sources. Prefer records with a BlueField part number; PCIe wins when both sources supply conflicting BlueField part numbers. Refer to [OEM part numbers for host–DPU pairing](../provisioning/boot-interfaces-and-dpu-modes.md#oem-part-numbers-for-hostdpu-pairing) to configure which inventory records identify a BlueField.

**Step 3 — Match inventory devices:**
Look up each inventory serial in the DPU serial map. A matching explored DPU BMC identifies the device as a DPU even when the host supplies no BlueField part number. Keep the inventory part number when present and use the DPU BMC report when it is missing.

**Step 4 — Include configured DPU serials:**
Always consider `expected_machine.fallback_dpu_serial_numbers`, including when host inventory is fully matched. Trim and deduplicate these serials, ignoring blank entries. Resolve them against explored DPU BMCs and combine the resulting matches with inventory matches. A serial present in both sources contributes only one DPU match.

Every configured serial must be discovered and its DPU ready before ingestion. After replacing a DPU (RMA), update or remove its old serial in `fallback_dpu_serial_numbers`. A stale entry blocks ingestion even when every DPU reported by the host has been found and is ready.

### Validation

Before accepting a pairing, NICo validates:

- **DPU mode**: A successful mode-change request defers ingestion until a later pass. After mode checks succeed, devices reporting NIC mode count toward pairing completeness but are not attached as managed DPUs. A missing Redfish mode does not itself block attachment; supported BF4 devices can pair without reporting DPU or NIC mode.
- **DPU model configuration**: Site Explorer resolves the target mode from the host's DPU policy and the device part number. Mode changes require a host power cycle, and ingestion waits for the changes to take effect.
- **Completeness**: Every configured serial must have an explored DPU BMC, and every matched DPU must be ready. Ready matches must also cover the reported DPU count. Configured DPUs can fill unmatched reported slots when host serials are incorrect, without counting those slots twice. Inventory records without usable serials do not add slots. Incomplete pairings are deferred.

### Ingestion

Once the host meets the pairing and readiness requirements, Site Explorer starts ingestion through the ManagedHost state machine.

**Key files:**

- `crates/site-explorer/src/endpoint_exploration_report_ext.rs`: inventory collection and serial deduplication
- `crates/site-explorer/src/host_dpu_matches.rs`: inventory and configured-serial matching, expected DPU count
- `crates/site-explorer/src/lib.rs`: `configure_host_dpus()` with mode configuration and readiness checks

## 4. DPU Provisioning

After pairing, NICo provisions managed DPUs with the software they need to serve the host.

### Boot Configuration

For the iPXE installation path, NICo requests a one-time UEFI HTTP boot for the DPU. DPF-managed ingestion delegates installation to DPF. For other hosts, NICo uses direct Redfish BFB installation when the site configuration enables DPU Secure Boot and every DPU supports that path. For the iPXE path, the PXE server selects boot instructions based on machine type and architecture:

- **ARM (BlueField DPUs)**: `carbide.efi` and `carbide.root` with `machine_id` and `server_uri` as kernel arguments
- **x86 (Hosts)**: `scout.efi` with machine discovery parameters (`cli_cmd=auto-detect`)

### DPU Restart

NICo restarts the DPU to trigger network boot. It requests `ForceRestart` for an `On` or `Paused` DPU and `On` for an `Off` DPU. A standard Redfish restart looks like this:

```http
POST /redfish/v1/Systems/{system_id}/Actions/ComputerSystem.Reset
Body: {"ResetType": "ForceRestart"}
```

The power control operation supports multiple reset types: `On`, `ForceOff`, `GracefulShutdown`, `GracefulRestart`, `ForceRestart`, `ACPowercycle`, `PowerCycle`.

### Installation

On the iPXE path, after UEFI HTTP boot, the DPU:

1. Fetches `carbide.efi` and `carbide.root` from the NICo PXE server over HTTP
1. Boots with `machine_id` and `server_uri` kernel arguments and its DPU cloud-init user-data URL
1. Installs and starts the DPU agent (`dpu-agent`), which connects back to NICo Core over gRPC

**Key files:**

- `crates/api-core/src/ipxe.rs` — iPXE instruction generation by machine type and architecture
- `pxe/ipxe/local/embed.ipxe` — iPXE boot script template
- `crates/machine-controller/src/platform_config.rs` — DPU platform settings and one-time HTTP boot

## 5. Host Configuration and Boot

NICo configures the host BIOS and boot order through the selected backend.

### BIOS Attribute Setting

NICo applies platform-specific settings such as SR-IOV enablement. For host platform setup, the machine controller uses the selected `bios` driver with `bmc_backend = "drivers"` or the `libredfish` client with `bmc_backend = "libredfish"`. The driver path also checks Secure Boot and requests disablement if the host reports it enabled.

The writable settings URI can differ across firmware versions. For example, a BMC can advertise `/Bios/SD` instead of `/Bios/Settings`. Typical calls include:

```http
GET  /redfish/v1/Systems/{id}/Bios           — Read attributes
PATCH /redfish/v1/Systems/{id}/Bios/Settings — Write attributes (pending next reboot)
```

### Boot Order Configuration

NICo puts the selected interface's HTTP boot option first in the persistent UEFI boot order. A managed-DPU host normally boots from its primary DPU but can instead use a declared integrated HostInband NIC. A zero-DPU host uses its selected host NIC. Refer to [Boot Interfaces and DPU Policies](../provisioning/boot-interfaces-and-dpu-modes.md).

### Host Reboot

After submitting the boot-order change, the controller waits for any vendor job to reach `AwaitingReset`. If the job completes before a restart is needed, or the boot order already matches, the controller proceeds directly to verification. If a vendor job fails or is missing when the controller expects it, the controller enters recovery. For a change that requires a restart, the controller restarts the host, waits for any pending vendor job to complete, and verifies the boot order.

NICo requests `ForceRestart` for a running host and `On` for an off host. On systems where a Redfish restart cuts DPU power, the `redfish_restart_cuts_dpu_power` quirk directs the standard power driver to restart the host over IPMI.

**Key files:**

- `crates/machine-controller/src/platform_config.rs` — Host platform configuration and boot-order checks
- `crates/bmc-drivers/src/power/standard.rs` — Standard power control and IPMI restart selection

## 6. Ongoing Monitoring

The `nico-hw-health` service monitors both host and DPU BMCs over Redfish. Endpoint discovery calls `find_machine_ids` with `include_dpus: true`. Each monitored BMC has its own collectors:

- **Health monitor** — sensor collection and health alert reporting
- **Firmware collector** — firmware inventory polling
- **Logs collector** — BMC event log collection

Each collector runs independently per BMC endpoint, meaning a host with two DPUs will have three sets of collectors (one for the host BMC, one for each DPU BMC).

### Firmware Inventory

The `FirmwareCollector` periodically queries each BMC's firmware inventory using **nv-redfish**:

```rust
let service_root = ServiceRoot::new(bmc.clone()).await?;
let update_service = service_root.update_service().await?;
let firmware_inventories = update_service.firmware_inventories().await?;
```

This translates to:

```http
GET /redfish/v1
GET /redfish/v1/UpdateService
GET /redfish/v1/UpdateService/FirmwareInventory
GET /redfish/v1/UpdateService/FirmwareInventory/{id}  (for each item)
```

Each firmware item that reports a `Version` becomes a firmware event; items
without one are skipped. Only these sinks record it:

- **Tracing sink** (`[sinks.tracing]`) — logs a `Firmware info event` line with
  `endpoint`, `collector`, `firmware_name` (the item's `Name`), and `version`.
- **OTLP sink** (`[sinks.otlp]`) — exports a log record with the body
  `<Name>: <Version>` and the single attribute `event.type=firmware`; the record
  has no `firmware_name` or `version` attribute. Each target queues one pending
  record per endpoint and `Name`, so when two items on an endpoint share a
  `Name`, or a newer event arrives before the queue drains, the later event
  replaces the queued one and only its version is exported.

Both sinks are disabled by default. The Prometheus sink does not export firmware
versions, so `/telemetry` has no firmware series.

### Sensor Collection

Sensors (temperature, fan speed, power consumption, current draw) are collected at configurable intervals:

| Config Parameter | Default | Description |
|---|---|---|
| `sensor_fetch_interval` | 60 seconds | How often sensors are polled |
| `include_sensor_thresholds` | true | Export critical-threshold metric attributes and reading-range series |
| `include_sensor_paths` | Empty list | Globs for Redfish sensor resource IDs to poll |

Set `include_sensor_paths` under `[collectors.sensors]` to reduce sensor GETs. The
list applies to all BMCs monitored by the instance. Patterns match the full,
case-sensitive Redfish `@odata.id`. A single `*` matches within one path segment.
Use `?` or a character class such as `[0-3]` or `[!0-3]` to match one
character within a segment. A full `**` segment can match across segments.
A normal sweep polls all discovered sensors if the list is omitted or empty.
If a nonempty list matches no sensors on a BMC, the collector polls no sensors
on that BMC and logs a warning when it enters that state. A recovery probe
reads at most 1 sensor from the list a normal sweep would use. Discovery still
enumerates sensor links. Invalid globs fail configuration loading when the
sensor collector is enabled. Restart hw-health to apply changes.

For example, the following configuration selects HGX GPU and CPU power sensors
on BMCs that advertise matching paths.

```toml
[collectors.sensors]
include_sensor_paths = [
  "/redfish/v1/Chassis/HGX_GPU_*/Sensors/HGX_GPU_*_Power_0",
  "/redfish/v1/Chassis/HGX_CPU_*/Sensors/ProcessorModule_*_CPU_*_Power_*",
]
```

For Helm deployments, see
[sensor selection in the Monitoring and Health guide](../operations/monitoring-health.md#sensor-selection).

Excluded sensors and sensors whose reads fail contribute no health results.
Core replaces the previous `hardware-health.bmc-sensors` report for the same
target when it accepts a new report from that source. The replacement can clear
alerts for omitted sensors, including sensors a one-sensor recovery probe leaves out.

The health report sinks skip empty reports by default, so Core keeps the
previous report. To allow an empty report to replace the previous report, set
`skip_empty_reports = false`
in the [hardware health service configuration](../operations/monitoring-health.md#hardware-health-service-configuration)
under `[sinks.health_report]`, `[sinks.switch_health_report]`, or
`[sinks.power_shelf_health_report]`, depending on the target.

Sensor, entity discovery, entity metrics, and SSE event-record fetches use the
global `bmc_request_concurrency` limit. It defaults to four concurrent Redfish
operations per BMC.

Sensor data is read from:

```http
GET /redfish/v1/Chassis/{id}/Sensors
GET /redfish/v1/Chassis/{id}/Sensors/{sensor_id}
```

During a normal filtered sweep with a saved service root, `nv-telemetry-redfish`
reads selected references to `/redfish/v1/Chassis/{id}/Sensors/{sensor_id}`. It uses
the last successful `/redfish/v1` response from hw-health, so the reads require no
additional service-root GET. These reads require a versioned Sensor `@odata.type`.

Recovery probes and filtered sweeps without a saved service root read selected
chassis sensor references directly through the same hw-health document cache.
Discovery, unfiltered sweeps, and other sensor link forms use the existing
Redfish reader.

Sensor types include: Temperature (Cel), Rotational/Fan (RPM), Power (W), and Current (A).

Sensor measurements are exported as Prometheus metrics on `/telemetry` on port 9009. Health reports derived from collected hardware events are submitted separately to NICo Core through `InsertMachineHealthReport` for health aggregation.

**Key files:**

- `crates/health/src/collectors/firmware.rs` — `FirmwareCollector` using `nv-redfish`
- `crates/health/src/discovery/spawn.rs` — Starts collectors per endpoint
- `crates/health/src/config.rs` — Polling intervals and concurrency configuration

## Redfish Libraries

NICo uses the [BMC Driver Platform](redfish/bmc_driver_platform.md) for all new hardware support. Its drivers use [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish) for Redfish access. Site Explorer and hardware health collectors also use `nv-redfish` for inventory.

Starting with NICo v2.6, `bmc_backend` defaults to `"drivers"`. Sites can set `bmc_backend = "libredfish"` to keep the deprecated [libredfish](https://github.com/dsx-ai-factory/libredfish) backend during migration. Some calls still use `libredfish` even when `bmc_backend = "drivers"`. For rollout instructions, refer to [Configuring BMC Drivers](../configuration/bmc-drivers.md).

If a firmware update changes the Redfish behavior a deployment needs, check the dependencies in the deployed NICo tag. Refer to [Getting Redfish Library Fixes into NICo](../development/new_hardware_support.md#getting-redfish-library-fixes-into-nico) for version checks, backports, and site-owned builds.

During a [normal filtered sweep with a saved service root](#sensor-collection),
`nv-telemetry-redfish` validates selected chassis sensor payloads read through
the existing hw-health BMC client.

## Redfish Endpoints Reference

For the complete list of Redfish endpoints and their required response fields,
refer to [Redfish Endpoints Reference](redfish/endpoints_reference.md).
