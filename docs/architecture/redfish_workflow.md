# Redfish Workflow

NICo uses [DMTF Redfish](https://www.dmtf.org/standards/redfish) to discover, provision, and monitor bare-metal hosts and their DPUs through BMC (Baseboard Management Controller) interfaces. This document traces the end-to-end workflow from initial DHCP discovery through ongoing monitoring.

For the overall NICo architecture and component responsibilities, see [Overview and components](overview.md). The Site Explorer component described there is the primary consumer of Redfish APIs.

## Workflow Summary

```text
DHCP Request (BMC)
  → NICo DHCP (Kea hook)
    → NICo Core (gRPC discover_dhcp)
      → Site Explorer probes Redfish endpoint
        → Authenticates, collects inventory
          → Pairs DPUs to hosts via serial number matching
            → Provisioning:
               1. Set DPU boot to HTTP IPv4 UEFI
               2. Power cycle DPU via Redfish
               3. DPU PXE boots nico.efi
               4. BIOS config (SR-IOV, etc.)
               5. Set host boot order (DPU first)
               6. Power cycle host via Redfish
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
See [Shared HostInband for a Host BMC and Host OS](../provisioning/ip-and-network-configuration.md#15-shared-hostinband-for-a-host-bmc-and-host-os).

The Kea hook is implemented as a Rust library with C FFI bindings. When a DHCP packet arrives, the hook:

1. Extracts the MAC address, vendor class string, relay address, circuit ID, and remote ID from the DHCP packet
2. Builds a `Discovery` struct with these fields
3. Sends a gRPC `discover_dhcp()` request to NICo Core with the MAC and vendor string
4. Receives back a `Machine` response containing the network configuration (IP address, gateway, etc.) to return to the BMC

The vendor class string is parsed to identify the BMC type and capabilities. DHCP entries are tracked in the database by MAC address and associated with machine interfaces.

**Key files:**

- `crates/dhcp/src/discovery.rs` — `Discovery` struct and FFI entry points (`discovery_fetch_machine`)
- `crates/dhcp/src/machine.rs` — `Machine::try_fetch()` sends gRPC discovery request
- `crates/dhcp/src/vendor_class.rs` — Vendor class parsing and BMC type identification
- `crates/api-model/src/dhcp_entry.rs` — `DhcpEntry` database model

## 2. Redfish Endpoint Probing and Inventory

Once NICo knows about a BMC IP from DHCP, the Site Explorer component continuously probes and inventories it via Redfish.

### Probing

Site Explorer first sends an anonymous (unauthenticated) GET to `/redfish/v1` (the Redfish service root) to detect the BMC vendor. The `RedfishVendor` enum identifies the vendor from the service root response, which determines vendor-specific behavior for subsequent operations.

### Authentication

After vendor detection, Site Explorer creates an authenticated Redfish session using one of three methods:

- **Anonymous** — Used for initial probing only
- **Direct** — Username/password from the Expected Machines manifest (factory defaults)
- **Key** — Credential key lookup by BMC MAC address (after credential rotation)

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
assembly rules. See [Select the host inventory serial number](../provisioning/ingesting-hosts.md#select-the-host-inventory-serial-number)
for selectors, precedence, and rollout.

**Key files:**

- `crates/site-explorer/src/redfish.rs` — `RedfishClient`: `get_redfish_vendor()`, `create_redfish_client()`, inventory queries
- `crates/site-explorer/src/bmc_endpoint_explorer.rs` — `BmcEndpointExplorer` orchestrates credential lookup and exploration
- `crates/api-model/src/bmc_info.rs` — `BmcInfo` model (IP, port, MAC, firmware version)

## 3. DPU-Host Pairing

Once Site Explorer has explored both host BMCs and DPU BMCs, it matches them into host-DPU pairs using serial number correlation. This is the core logic that answers: "which DPU belongs to which host?"

### Matching Algorithm

Site Explorer combines PCIe and chassis inventory with configured DPU serials. Hosts with `dpu_policy = "ignore"` skip DPU matching.

**Step 1 — Build DPU serial number map:**
For each explored DPU endpoint, extract its pairing serial number and create a map: `DPU serial → explored endpoint`.

**Step 2 — Collect PCIe and chassis inventory:**
Collect devices from `system.pcie_devices` and chassis inventory. A BlueField chassis with a usable serial supplies its own identity; otherwise its network adapters supply the device serials. Trim whitespace, omit missing or blank serials, and deduplicate devices across both sources. Prefer records with a BlueField part number; PCIe wins when both sources supply conflicting BlueField part numbers. See [OEM part numbers for host–DPU pairing](../provisioning/boot-interfaces-and-dpu-modes.md#oem-part-numbers-for-hostdpu-pairing) to configure which inventory records identify a BlueField.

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

Once all DPUs are matched and validated, the host enters an "ingestable" state and Site Explorer kickstarts the ingestion process via the ManagedHost state machine.

**Key files:**

- `crates/site-explorer/src/endpoint_exploration_report_ext.rs`: inventory collection and serial deduplication
- `crates/site-explorer/src/host_dpu_matches.rs`: inventory and configured-serial matching, expected DPU count
- `crates/site-explorer/src/lib.rs`: `configure_host_dpus()` with mode configuration and readiness checks

## 4. DPU Provisioning

After pairing, the DPU must be provisioned with NICo software. This is orchestrated via Temporal workflows (in `nico-rest`) with Redfish power control (in `infra-controller`).

### Boot Configuration

The DPU is configured to boot from HTTP IPv4 UEFI, which directs it to the NICo PXE server. The PXE server serves different artifacts based on architecture:

- **ARM (BlueField DPUs)**: `nico.efi` with cloud-init user-data containing `machine_id` and `server_uri`
- **x86 (Hosts)**: `scout.efi` with machine discovery parameters (`cli_cmd=auto-detect`)

### Power Cycle

The DPU is power-cycled via Redfish to trigger the network boot:

```http
POST /redfish/v1/Systems/{system_id}/Actions/ComputerSystem.Reset
Body: {"ResetType": "GracefulRestart"}
```

The power control operation supports multiple reset types: `On`, `ForceOff`, `GracefulShutdown`, `GracefulRestart`, `ForceRestart`, `ACPowercycle`, `PowerCycle`.

### Installation

After PXE boot, the DPU:

1. Fetches `nico.efi` from the NICo PXE server over HTTP
2. Receives cloud-init configuration with its `machine_id` and NICo API endpoint
3. Installs and starts the DPU agent (`dpu-agent`), which connects back to NICo Core via gRPC

**Key files:**

- `crates/api/src/ipxe.rs` — iPXE instruction generation per architecture
- `pxe/ipxe/local/embed.ipxe` — iPXE boot script template
- `nico-rest/workflow/pkg/workflow/instance/reboot.go` — `RebootInstance` Temporal workflow
- `nico-rest/site-workflow/pkg/grpc/client/instance_powercycle.go` — Power cycle gRPC call to site agent

## 5. Host Configuration and Boot

With the DPU provisioned, NICo configures the host BIOS and boot order via Redfish.

### BIOS Attribute Setting

NICo sets BIOS attributes required for bare-metal infrastructure operation, including SR-IOV enablement and platform-specific settings. With `bmc_backend = "drivers"`, BIOS operations run through the selected `bios` capability driver in `crates/bmc-drivers/`. On the legacy `bmc_backend = "libredfish"` path, they use the `libredfish` `Redfish` trait (`bios()`, `set_bios()`, `machine_setup()`, `is_bios_setup()`, and `machine_setup_status()`).

These translate to Redfish calls:

```http
GET  /redfish/v1/Systems/{id}/Bios           — Read attributes
PATCH /redfish/v1/Systems/{id}/Bios/Settings — Write attributes (pending next reboot)
```

### Boot Order Configuration

The host boot order is set so the DPU's network interface is the primary boot device:

```rust
set_boot_order_dpu_first(bmc_ip, credentials, boot_interface_mac)
```

This configures the UEFI boot order to prioritize the DPU's PF MAC address, ensuring the host boots through the DPU's network path.

### Host Reboot

After BIOS and boot order changes, the host is power-cycled via Redfish to apply the configuration:

```http
POST /redfish/v1/Systems/{system_id}/Actions/ComputerSystem.Reset
Body: {"ResetType": "GracefulRestart"}
```

Power cycles are rate-limited to avoid excessive reboots (checked via `time_since_redfish_powercycle` against `config.reset_rate_limit`).

**Key files:**

- `crates/site-explorer/src/redfish.rs` — `set_boot_order_dpu_first()`, `redfish_powercycle()`
- `crates/site-explorer/src/bmc_endpoint_explorer.rs` — Orchestrates boot order with credential lookup

## 6. Ongoing Monitoring

Once hosts are provisioned, the `nico-hw-health` service continuously monitors **both host BMCs and DPU BMCs** via Redfish. The endpoint discovery calls `find_machine_ids` with `include_dpus: true`, so every BMC known to NICo (host and DPU) gets its own set of collectors:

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

Each firmware item's name and version is exported as a Prometheus gauge metric with labels:

- `serial_number` — Machine chassis serial
- `machine_id` — NICo machine UUID
- `bmc_mac` — BMC MAC address
- `firmware_name` — Component name (e.g., "BMC_Firmware", "DPU_NIC")
- `version` — Firmware version string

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

- `crates/health/src/firmware_collector.rs` — `FirmwareCollector` using nv-redfish
- `crates/health/src/discovery.rs` — Creates and manages collectors per endpoint
- `crates/health/src/config.rs` — Polling intervals and concurrency configuration

## Redfish Libraries

NICo uses **nv-redfish** and the **BMC Driver Platform** (`bmc-platform`, `bmc-drivers`, `bmc-runtime`, and `bmc-backend`) for Redfish access, with **libredfish** retained only as a deprecated legacy path during migration. Refer to the [workspace manifest](https://github.com/dsx-ai-factory/infra-controller/blob/main/Cargo.toml) for dependency versions.

| Component | Language | Used For | Location in Code |
| --- | --- | --- | --- |
| **BMC Driver Platform** (`bmc-drivers`) | Rust | Stateful BMC operations across 13 capabilities (power, BIOS, boot order, lockdown, accounts, firmware, console, DPU, storage, attestation, SuperNIC) when `bmc_backend = "drivers"` | `crates/bmc-platform/`, `crates/bmc-drivers/`, `crates/bmc-runtime/`, `crates/bmc-backend/` |
| [nv-redfish](https://github.com/NVIDIA/nv-redfish) | Rust | Site Explorer exploration, hardware health inventory collection, and the Redfish transport under the BMC Driver Platform | `crates/bmc-explorer/`, `crates/site-explorer/`, `crates/redfish/`, `crates/health/src/`, `crates/bmc-drivers/` |
| [libredfish](https://github.com/NVIDIA/libredfish) *(Deprecated)* | Rust | Legacy stateful BMC client used when `bmc_backend = "libredfish"` and for operations not yet moved to `bmc-backend` | `crates/site-explorer/`, `crates/bmc-backend/`, `crates/redfish/src/libredfish/` |

**BMC Driver Platform** organizes stateful BMC control into per-capability traits and compiled drivers selected by declarative identity rules and additive firmware quirks over `nv-redfish`. Refer to [BMC Driver Platform](redfish/bmc_driver_platform.md) for the architecture and [BMC Drivers Configuration](../configuration/bmc-drivers.md) for enabling `bmc_backend = "drivers"` and configuring site overrides.

**nv-redfish** uses a code-generation approach: CSDL (Redfish schema XML) is compiled into strongly typed Rust at build time and feature-gated so only needed Redfish services are compiled in.

**libredfish** *(Deprecated)* provides a monolithic `Redfish` trait with vendor-specific implementations (Dell, HPE, Lenovo, Supermicro, NVIDIA DPU/GB200/GH200/Viking). It is scheduled for removal once migration to the BMC Driver Platform completes.

During a [normal filtered sweep with a saved service root](#sensor-collection),
`nv-telemetry-redfish` validates selected chassis sensor payloads read through
the existing hw-health BMC client.

## Redfish Endpoints Reference

For the complete list of Redfish endpoints and their required response fields,
see [Redfish Endpoints Reference](redfish/endpoints_reference.md).
