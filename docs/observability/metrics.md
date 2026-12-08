# NICo Metrics

NICo components expose metrics in Prometheus format. This document describes how metrics
are exposed, what they measure and how to collect them using an OpenTelemetry Collector
DaemonSet or Prometheus ServiceMonitors.

For alerting thresholds, KPIs and PrometheusRule examples, see [alerts.md](alerts.md).

## 1. How metrics are exposed

Each NICo component runs an HTTP server exposing a `/metrics` endpoint in Prometheus text
format. The OpenTelemetry SDK creates metrics using the Meter API, then the
`opentelemetry-prometheus` exporter bridges them to a Prometheus registry served over HTTP.

The following components expose metrics at `/metrics`. Ports shown are defaults:

| Component | Port | Primary metrics |
|-----------|------|-----------------|
| nico-api | 1080 | State lifecycle, capacity, health, API performance |
| nico-api (per-object) | 9091 | Per-object state progress (disabled by default, high cardinality) |
| nico-hardware-health | 9009 | Hardware telemetry, sensor readings |
| nico-bmc-proxy | 1080 | BMC connection stats |
| nico-dhcp | 1089 | IPv4 lease counts, request handling |
| nico-dhcp6 (opt-in) | 1089 | IPv6 request, drop, and reply counts |
| nico-dns | 8053 | Query rates, resolution latency |
| nico-dsx-exchange-consumer | 9009 | Exchange message processing, queue drops |
| nico-machine-a-tron (UFM mock) | 9090 | UFM mock inventory reconciliation |
| nico-pxe | 8080 | Boot request counts |
| nico-ssh-console-rs | 9009 | Console sessions, BMC connections |
| nico-unbound (exporter) | 9167 | DNS resolver statistics |

The machine-a-tron metrics listener requires `ufmMock.enabled`, and the Unbound exporter
requires `exporter.enabled` in their respective subcharts. Both are enabled by default.

Health-probe routes vary by component. The nico-api main metrics listener exposes `/health`
for liveness and `/ready` for readiness. The nico-hardware-health metrics listener (default
port 9009) exposes `/livez` for liveness and has no readiness endpoint.

Most metrics in the [generated Core catalogue](core_metrics.md) use the `carbide_` prefix.
Use these replacements for the deprecated Site Explorer histograms.

- For switches, replace `site_explorer_create_switches_latency_seconds` with
  `carbide_site_explorer_create_switches_latency_seconds`.
- For power shelves, replace `site_explorer_create_power_shelves_latency_seconds` with
  `carbide_site_explorer_create_power_shelves_latency_seconds`.

Both names for each phase use the same values and buckets, and the legacy names remain
available. Each sample sums the time in creation calls the iteration reaches across
all passes. The duration includes failed calls and calls that create zero devices.
Site Explorer times device identification separately. If an iteration never reaches
a creation call for a device type, it records no sample for that type.

Metric types are indicated by the `# TYPE` comment in Prometheus exposition format. Some Core gauges, such
as `carbide_hosts_usable_count` and
`carbide_dpus_healthy_count`, use `_count` as a suffix; check the `# TYPE` metadata to
determine the actual metric type.

### Metrics Services and IPv6

Metrics-only Services use `ipFamilyPolicy: PreferDualStack`, which requests both Service address families when the cluster supports them and permits single-stack clusters. This includes the separate DHCPv4 and opt-in DHCPv6 targets, API metrics, hardware-health metrics and telemetry, DSX, BMC proxy, PXE, SSH console, and the telemetry collector. ServiceMonitor discovery still depends on reachable pod endpoints. A dual-stack Service does not configure IPv6 on the pods.

The combined `nico-unbound` Service preserves DNS on UDP/TCP 53 and exporter metrics on TCP 9167. It defaults to IPv4. `unbound.ipv6.enabled` optionally requests dual-stack exposure after you configure and verify the selected images. The Unbound ServiceMonitor selects its metrics label and named exporter port. [Unbound IPv6 Transport](../configuration/dns.md#unbound-ipv6-transport) describes the image/configuration contract and enablement checks.

The BlueField `nico-otelcol` chart defaults the Boolean `prometheusRemoteAccess` to `false`, binding its Prometheus exporter to `127.0.0.1:<prometheusPort>`. The `prometheusPort` chart value defaults to 9999 and accepts integers from 1 through 65535. For direct Service scraping over IPv4 or IPv6, explicitly set `prometheusRemoteAccess: true` in the chart values. The exporter then binds `:<prometheusPort>`, matching the Service's target port. DOCA Platform Framework (DPF) deployments accept this chart value through `dpf.services.otel.extra_helm_values`.

The collector uses `hostNetwork: true`, so enabling remote access exposes unauthenticated metrics on DPU host interfaces. Inbound routing and firewall rules determine reachability. Its existing OpenTelemetry Protocol (OTLP) export to the site gateway remains enabled and does not require `prometheusRemoteAccess`. The separate gateway scrape procedure uses this OTLP path.

The DSX and hardware-health binaries default to `[::]:9009`, and PXE defaults to `[::]:8080`. Explicit `CARBIDE_DSX_CONSUMER__METRICS__ENDPOINT`, `CARBIDE_HEALTH__METRICS__ENDPOINT`, and `PXE_BIND_ADDRESS` entries in `env` take precedence. For DSX and hardware-health, environment settings override the optional TOML file, which overrides binary defaults. PXE uses its bind address for both HTTP boot traffic and metrics. `PXE_BIND_PORT` overrides port 8080.

The shared TCP listener explicitly enables IPv4-mapped connections for an IPv6 wildcard, including on nodes with `net.ipv6.bindv6only=1`. If IPv6 socket creation or dual-stack configuration fails, it logs the cause and binds the IPv4 wildcard on the same port. Explicit addresses retain their family. Bind and listen errors propagate. Refer to [Deploy DHCPv6](../provisioning/dhcpv6-deployment.md) for the opt-in workload and metrics port contract.

### Opt-in IPv6 Scrape Discovery

Legacy Kubernetes `Endpoints` discovery exposes only a Service's primary address family. To discover IPv6 pod targets from dual-stack Services, use `EndpointSlice` discovery as well as reachable IPv6 pod addresses. `PreferDualStack` alone does not change the discovered targets.

For the bundled kube-prometheus-stack 59.1.0 installation, apply the optional [IPv6 scrape overlay](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/observability/values-nico-ipv6-scraping.yaml). It uses Prometheus 2.52's `additionalScrapeConfigs` and grants its service account read access to EndpointSlices. The pinned Operator 0.74.0 and existing custom resource definitions (CRDs) do not need an upgrade.

Before applying the overlay, deploy the NICo chart and Core image from the same repository revision, following the [image compatibility policy](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm/README.md#image-configuration). The chart's primary ServiceMonitors must carry `app.kubernetes.io/metrics`. The overlay excludes those labeled monitors from this Prometheus and replaces them with one IPv6-only primary-metrics job. Other collectors can continue selecting the same monitor objects. Optional hardware-health `/telemetry` and API per-object monitors retain their existing discovery. This recipe does not migrate those optional paths to IPv6.

If the optional DPU gateway is installed (`WITH_DPU=true`), first configure its wildcard metrics listener and apply the [metrics-only Service](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/observability/otel-collector-gateway-metrics.yaml). The [bundled gateway values](https://github.com/dsx-ai-factory/infra-controller/blob/main/helm-prereqs/observability/values-otel-collector-gateway.yaml) bind the exporter on all pod interfaces using `ports.prometheus.containerPort` (bundled default 9999). Existing installations that bind only the primary pod address need an endpoint update. The gateway pod must have a reachable IPv6 address in addition to its primary IPv4 address. The separate Service requests `PreferDualStack`, exposes TCP 9999, and targets the named `prometheus` pod port. The existing OTLP LoadBalancer and receiver retain their configuration.

For an existing gateway, update only the exporter endpoint and then apply the metrics Service:

```bash
helm upgrade otel-collector-gateway open-telemetry/opentelemetry-collector \
    --version 0.106.0 -n otel --reuse-values \
    --set-string 'config.exporters.prometheus/site.endpoint=:{{ .Values.ports.prometheus.containerPort }}' \
    --wait --timeout 300s
kubectl apply -f helm-prereqs/observability/otel-collector-gateway-metrics.yaml
```

The quoted `--set-string` value follows the installed `ports.prometheus.containerPort` override. `--reuse-values` retains the installed image, certificates, site label, ports, and LoadBalancer settings. If you use the upstream chart's `alternateConfig`, apply the same endpoint change there because it replaces `config` entirely. If you use a custom gateway release, namespace, or `nameOverride`, also adjust the metrics Service selector and scrape discovery. The IPv6 scrape overlay replaces the gateway's static DNS target with IPv6 EndpointSlices from this metrics-only Service. It discovers no gateway targets until that Service has IPv6 endpoints.

Before switching Prometheus, verify that every selected pod has a reachable IPv6 address and that its `/metrics` endpoint responds through that address from the collector's network. Check any explicit DSX, hardware-health, and PXE listener overrides to ensure they accept IPv6 metrics connections. Unbound additionally requires `unbound.ipv6.enabled=true`. Keep the existing collection until these checks pass.

After verifying the NICo endpoints and configuring any installed gateway, switch Prometheus:

```bash
helm upgrade obs prometheus-community/kube-prometheus-stack \
    --version 59.1.0 -n monitoring --reuse-values \
    -f helm-prereqs/observability/values-nico-ipv6-scraping.yaml
```

Unbound's exporter remains on `nico-unbound:9167`, while the scrape job excludes DNS ports. The job discovers both independent DHCP metrics targets and selects only IPv6 EndpointSlices, preventing duplicate IPv4/IPv6 scrapes.

The overlay covers built-in component names. Custom `nameOverride` values require corresponding changes to both Service selection and ServiceMonitor exclusions. Preserve site-specific scrape jobs, role-based access control (RBAC) rules, and selector expressions when merging the overlay: Helm replaces lists. Retain the wildcard exporter endpoint on subsequent gateway upgrades, and reapply the Prometheus overlay after rerunning the observability installer.

For an existing hand-written Prometheus or OpenTelemetry (OTel) scrape job, replace its legacy NICo job with the overlay's `nico-ipv6` job and grant that collector's service account the same EndpointSlice permissions. If it also scrapes the DPU gateway, configure the gateway as above and replace its gateway job with the overlay's `otel-collector-gateway` job. Keep the EndpointSlice metadata names in the relabel rules. The old `__meta_kubernetes_endpoint_port_name` label is unavailable with this discovery role.

## 2. What the metrics tell you

NICo metrics fall into several categories, each answering different operational questions.

### State lifecycle: "Are machines progressing normally?"

The state controller is the heart of NICo's lifecycle management. It tracks machines,
network segments, IB partitions and other objects through their lifecycle states. For
each object type, you get metrics showing current distribution across states, SLA
violations, time-in-state histograms and transition counts.

The most important metric pattern is `carbide_<object>_per_state_above_sla`. This counts
objects stuck longer than the configured threshold for that state. Any non-zero value
means something is blocking normal lifecycle progression and warrants investigation.
Common causes include BMC connectivity issues, PXE boot failures or external service
timeouts.

Related metrics include:

- `carbide_<object>_per_state` - current count per state
- `carbide_<object>_time_in_state_seconds` - histogram of elapsed seconds in state
- `carbide_<object>_with_state_handling_errors_per_state` - gauge of objects with error,
grouped by state, substate and error name

### Capacity: "How much headroom do we have?"

Capacity metrics answer whether you can accept new workloads. The machine controller
exposes `carbide_hosts_usable_count` and `carbide_gpus_usable_count` showing hosts and
GPUs available for allocation. The `carbide_available_ips_count` metric tracks IP
address pool exhaustion.

The `carbide_resourcepool_free_count` and `carbide_resourcepool_used_count` gauges
report available and allocated values, respectively, for each resource pool, identified
by the `pool` label. Watch for pools approaching zero availability before tenants start
seeing allocation failures.

These counts are absent before the first successful statistics check, after a failed
check, or when the data is too old. Also monitor `carbide_resourcepool_stats_available`
and `carbide_resourcepool_stats_fresh` to check whether pool data is available and up
to date. See the [metrics reference](core_metrics.md) for their meanings.

### Health: "What's broken right now?"

Health metrics reveal infrastructure problems. The machine controller exposes
`carbide_hosts_health_status_count` showing aggregate host health across the fleet.

For detailed breakdowns, `carbide_hosts_unhealthy_by_probe_id_count` and
`carbide_hosts_unhealthy_by_classification_count` label unhealthy hosts by probe type
and classification. This tells you not just how many hosts are unhealthy but why - sensor
warnings, agent connectivity failures, validation errors, etc.

DPU report freshness and reported health are separate:

- `carbide_dpus_up_count` counts DPUs with a network status observation within the
  configured DPU up threshold (five minutes by default).
- `carbide_dpus_healthy_count` counts DPUs whose latest DPU agent health report has
  no alerts. A clean last report does not prove that the DPU is still reporting.
- `carbide_dpu_health_check_failed_count` counts DPU health alerts by `probe_id` and
  `probe_target`; `failure` combines those labels for display. One DPU can fail
  multiple probes. These counts are not a unique unhealthy-DPU count or percentage.

Do not subtract healthy from up or divide their difference by up. A timed-out DPU
can count toward neither gauge, hiding its failure. A stale DPU with a clean last
report can count as healthy but not up, making the difference negative. The
controller replaces a clean report with `HeartbeatTimeout` for `forge-dpu-agent`
after the DPU up threshold expires; metrics reflect that update on a later
controller iteration.

Use `carbide_dpu_health_check_failed_count{fresh="true"} > 0` to find failures by
probe and target, including heartbeat timeouts. No failure series is emitted when
there are no alerts. An empty result can therefore mean no failures or missing
telemetry. Check that `carbide_dpus_up_count{fresh="true"}` is present in the same
site and controller scope; a present value of zero is different from no series.
The `fresh` label describes the controller's metrics snapshot, not each DPU report.

The dashboards leave missing failure series empty and show the up and healthy
gauges separately. Do not use an unconditional `or vector(0)` to fill gaps: it
would also show zero when telemetry is missing. Keep missing or stale telemetry
visible through a separate availability alert.

### Discovery: "Is site explorer finding everything?"

Site explorer continuously discovers infrastructure. The `carbide_site_explorer_*` metrics
show discovery status, result counts and any mismatches between expected and actual
inventory. Rising error counts or stale discovery timestamps indicate connectivity issues
with BMCs or switches.

### Firmware management

Host firmware metrics count machines rather than operations.
`carbide_pending_host_firmware_update_count` is the number of hosts the drift
query currently selects as needing firmware work, and
`carbide_active_host_firmware_update_count` is the number of hosts whose
top-level state is `HostReprovision`; assigned-host firmware substates are not
included. See the [host firmware guide](../operations/firmware-updates/host-firmware.md)
for the full metric table. The pre-ingestion manager metrics
(`carbide_preingestion_*`) track firmware image preparation.

### API performance

The nico-api exposes detailed request metrics. `carbide_api_grpc_server_duration_milliseconds`
is a histogram of request latency by method. Watch p95 and p99 for SLO monitoring.

Database performance appears in `carbide_db_pool_*` metrics showing connection pool
utilization. Low idle connections or high wait times indicate database contention.

Vault metrics (`carbide_api_vault_requests_*`) track secret management operations. Failures
here cascade to certificate issuance and machine provisioning.

### Hardware health service

The nico-hardware-health component has two separate metrics endpoints. The `/metrics` endpoint
exposes service-level metrics (probe success rates, scrape latency). The `/telemetry`
endpoint exposes raw sensor readings (temperatures, power, fan speeds) collected via
Redfish from BMCs.

<Tip>
The telemetry endpoint is high-cardinality due to per-sensor labels. Enable it only when
your metrics backend can handle the volume and you need sensor-level visibility.
</Tip>

For power-shelf endpoints, the telemetry endpoint also publishes controller and chassis
power evidence. Status series are informational gauges with a fixed value of `1`; the
state lives in the labels. The state and health label values listed below are Redfish
enums rendered in snake case, so they stay bounded. Identity labels such as `manager_id`
and `firmware_version` are strings, one value per controller.

Series names are exported as `carbide_hardware_health_hw_<series>_<unit>`, for example
`carbide_hardware_health_hw_manager_status_state`. Every series also carries the
endpoint labels shared by all telemetry: `endpoint_key` always, plus `serial_number`,
`rack_id`, and `power_shelf_id` when each is known for the endpoint.

| Series | Unit | Labels | Source |
|---|---|---|---|
| `powersupply_capacity` | watts | | `PowerSupply.PowerCapacityWatts`, else the LiteOn OEM `CapacityWatts` string |
| `powersupply_status` | state | `powersupply_state`, `powersupply_health` | `PowerSupply.Status` |
| `powersupply_output_enabled` | bool | | Delta OEM `Oem.deltaenergysystems.Power`, `1` when the supply is outputting power |
| `powersupply_fan_speed_target` | percentage | | Delta OEM `Oem.deltaenergysystems.FanSpeedTarget`, where `0` means the supply controls its own fan |
| `chassis_max_power` | watts | | `Chassis.MaxPowerWatts` |
| `chassis_status` | state | `chassis_state`, `chassis_health`, `chassis_power_state` | `Chassis.Status`, `Chassis.PowerState` |
| `power_subsystem_status` | state | `power_subsystem_state`, `power_subsystem_health` | `Chassis.PowerSubsystem.Status` |
| `manager_status` | state | `manager_id`, `manager_state`, `manager_health`, `manager_power_state`, `firmware_version` | `Manager.Status`, `Manager.PowerState`, `Manager.FirmwareVersion` |
| `manager_last_reset` | seconds | `manager_id` | `Manager.LastResetTime`, as seconds since the Unix epoch |

Absent Redfish fields are omitted rather than defaulted: a status gauge is emitted when
any of its source fields is present, and each label appears only when its own field does.
`powersupply_capacity` and `powersupply_status` are emitted for every endpoint that exposes
power supplies; the chassis and manager series are emitted for power-shelf endpoints only.
`powersupply_output_enabled` and `powersupply_fan_speed_target` have no standard Redfish
source, so they are emitted only for supplies carrying the Delta OEM schema.
The manager series come from the `[collectors.manager]` section, which is enabled by
default with a five-minute `poll_interval`.
LiteOn PF-1333-7R firmware r1.3.8 omits `PowerCapacityWatts` and reports the capacity as the
string `CapacityWatts` in its OEM schema; the collector uses that string only when the
standard field is absent, and omits the series when the string is not a finite positive
number. A vendor value
outside the Redfish enum is rendered as `unsupported_value`; for example, LiteOn
PF-1333-7R firmware r1.3.8 reports `Status.State` as `Standby`, which is not a Redfish
`State` member.

Sensor series carry the `upper_critical_threshold` and `lower_critical_threshold` labels
only when the BMC reports that threshold. An absent threshold is omitted rather than
written as `0`.

The chassis `PowerSubsystem` on LiteOn PF-1333-7R firmware r1.3.8 exposes `Status` only
and no `PowerSupplyRedundancy` group, so no redundancy series is published. Consumers
derive redundancy from `power_subsystem_health` and the per-supply series.

Power-shelf health reports exported over OTLP carry per-alert detail only when the target
sets `include_alert_details = true` on its `[[sinks.otlp.targets]]` entry. A shelf reports
far fewer than the 64-alert serialization bound, so `health_report.alerts.dropped` is not
expected. See the
[OTLP health-report log contract](../architecture/health_aggregation.md#otlp-health-report-log-contract).

Log records whose Redfish `MessageId` is null or empty carry up to two extra attributes
derived from the OpenBMC `Family` or `Family ( component ... )` message shape:
`message_family` (for example `PowerDevicePresence`) and, when the parenthesised form is
present, `redfish.component` (for example `powerdevice1`). Free-text messages yield
neither. Records with a `MessageId` keep it unchanged and do not carry these attributes.
The periodic log collector and the SSE collector derive the attributes the same way.

LiteOn PF-1333-7R firmware r1.3.8 leaves `MessageId` null on every event log entry. The
message families below were observed across four shelves, 400 retained entries each, on
2026-09-14, with the listed Redfish `Severity`. The trailing token of the parenthesised
detail is the IPMI event direction: `Assert` means the family's condition began and
`Deassert` means it ended. The firmware names most transitions as separate asserted
families, so `Deassert` appeared only on `PowerDeviceAbsence`, where it records a power
device becoming present again. `Severity` follows the family, not the direction. The
collector forwards every entry unchanged; the direction stays in the message text.

| `message_family` | Observed form | Observed `Severity` |
|---|---|---|
| `BmcFirmwareUpdateCompleted` | Assert | OK |
| `BmcFirmwareUpdateFailure` | Assert | Critical |
| `BmcSystemBootComplete` | Assert | OK |
| `BmcUnsupportedChassis` | Assert | Warning |
| `PowerDeviceAbsence` | Deassert | OK |
| `PowerDeviceFirmwareUpdate` | Assert | OK |
| `PowerDeviceInputUnderVoltageFault` | Assert | Critical |
| `PowerDeviceInsufficientInputVoltageOff` | Assert | OK |
| `PowerDeviceOff` | Assert | OK |
| `PowerDeviceOn` | Assert | OK |
| `PowerDevicePowerNotGood` | Assert | OK |
| `PowerDevicePresence` | Assert | OK |

### Network services

Supporting services expose their own metrics. nico-dhcp tracks lease operations and
request handling. nico-dns exposes query rates and resolution latency.

### Console services

nico-ssh-console-rs exposes legacy `ssh_console_*` metrics for console sessions,
BMC connections, and errors, plus `carbide_ssh_console_*` counters.
`carbide_ssh_console_bmc_recovery_attempts_total` counts iterations of the BMC
connection recovery loop, excluding each client's initial iteration. This
service-wide counter has no labels, survives BMC client recreation, and resets
when the service restarts. The legacy `ssh_console_bmc_recovery_attempts` gauge
provides per-machine values through its `machine_id` label and resets when that
client is recreated. `carbide_ssh_console_stream_lines_dropped_total` counts lines
omitted from individual console-log gRPC streams. Its `reason` label is
`client_queue_full` or `completed_line_broadcast_lag`.

## 3. Collection architecture

```mermaid
flowchart LR
    subgraph Node
        A[nico-api :1080]
        B[nico-bmc-proxy :1080]
        C[other components]
    end
    D[otel-collector DaemonSet]
    E["OTLP Backend<br/>(VictoriaMetrics, Mimir, etc.)"]

    A --> D
    B --> D
    C --> D
    D -->|OTLP/HTTP| E
```

### ServiceMonitor configuration

NICo Helm charts include ServiceMonitor resources for Prometheus Operator environments.
This requires Prometheus Operator CRDs to be installed in the cluster. Enable ServiceMonitors
in Helm values:

```yaml
serviceMonitor:
  enabled: true
  interval: 30s
```

For nico-hardware-health, there are separate ServiceMonitors for service metrics and
hardware telemetry. Enable telemetry scraping only when storage allows:

```yaml
serviceMonitor:
  enabled: true        # /metrics endpoint
telemetryServiceMonitor:
  enabled: false       # /telemetry endpoint (high cardinality)
```

### OTel Collector configuration

Configure the prometheus receiver for Kubernetes service discovery. This example scrapes
the primary `/metrics` endpoints for nico-api, nico-dhcp, nico-pxe and
nico-hardware-health. It selects the chart-defined `app.kubernetes.io/metrics` Service
label and the corresponding endpoint port name (`http` or `metrics`); no
`prometheus.io/scrape` annotation is required. Set `names` to the installation namespace
and adjust the label values in `regex` if using chart `nameOverride` values.

The selection excludes the optional nico-api per-object metrics Service. For
nico-hardware-health `/telemetry` (high-cardinality sensor data), add a separate scrape
job selecting the nico-hardware-health metrics label and the `metrics` port name, with
its metrics path set to `/telemetry`.

<Note>
If running as a DaemonSet, each replica will independently discover and scrape
all targets, duplicating samples. For DaemonSet deployments, implement target
allocation/sharding via the [Target Allocator](https://opentelemetry.io/docs/kubernetes/operator/target-allocator/).
</Note>

```yaml
receivers:
  prometheus:
    config:
      scrape_configs:
        - job_name: 'nico'
          kubernetes_sd_configs:
            - role: endpoints
              namespaces:
                names: [nico-system]
          relabel_configs:
            - source_labels:
                - __meta_kubernetes_service_label_app_kubernetes_io_metrics
                - __meta_kubernetes_endpoint_port_name
              action: keep
              regex: '(nico-api|nico-dhcp|nico-pxe);http|nico-hardware-health;metrics'

processors:
  batch: {}

exporters:
  # VictoriaMetrics single-node
  otlphttp:
    endpoint: http://victoriametrics:8428/opentelemetry/v1/metrics
  # VictoriaMetrics cluster: http://vminsert:8480/insert/0/opentelemetry/v1/metrics
  # Grafana Mimir: http://mimir:8080/otlp/v1/metrics

service:
  pipelines:
    metrics:
      receivers: [prometheus]
      processors: [batch]
      exporters: [otlphttp]
```

## 4. Per-object state metrics endpoint

The nico-api state controller can expose per-object state progress metrics from a
**dedicated listener** separate from the main `/metrics` endpoint. This feature is
disabled by default because it produces O(fleet) cardinality - one series per object
for each metric.

While aggregate metrics like `carbide_machines_per_state_above_sla` tell you *how many*
machines are stuck, per-object metrics tell you *which* - critical at 100k-machine scale
for identifying individual stuck objects.

### Metrics exposed

| Metric | Type | Purpose |
|--------|------|---------|
| `carbide_object_state_entered_timestamp_seconds` | gauge | Current state as join key + exact state age (`time() - value`). One series per live object. |
| `carbide_object_state_sla_seconds` | gauge | Resolved SLA for current state. Alerts never change when SLA policy does. |
| `carbide_object_manual_intervention_required` | gauge | Value 1 when operator action needed; `reason` is a bounded token. |
| `carbide_object_info` | gauge | Stable traits (rack, SKU, vendor, model) for joins, similar to `kube_node_info`. |
| `carbide_machine_dpu_info` | gauge | Host-to-DPU associations (one series per DPU). |
| `carbide_machine_instance_info` | gauge | Machine-to-instance and tenant associations. |

The state metrics and `carbide_object_info` use labels `object_type` and `object_id`.
State metrics add `state` and `substate` labels. The association metrics use their own
labels instead: `carbide_machine_dpu_info` has `machine_id` and `dpu_id`, and
`carbide_machine_instance_info` has `machine_id`, `instance_id`, and `tenant_org`.
These series exist only while true: transitions replace entries, deletions clear them
immediately.

### Configuration

Enable via TOML configuration:

```toml
[observability.per_object_state_metrics]
enabled = true                    # default: false
listen_address = "[::]:9091"      # dual-stack default
# Defaults to all supported types; also valid: network_segment, vpc_prefix,
# spdm_attestation, ib_partition, nvlink_domain, extension_service
object_types = ["machine", "switch", "power_shelf", "rack"]
```

The `object_types` field deserializes into an enum, so a mistyped token fails config
parsing instead of silently emitting nothing.

### Helm configuration

Enable via Helm values:

```yaml
service:
  perObjectStateMetrics:
    enabled: true
    port: 9091
    objectTypes:
      - machine
      - switch
      - power_shelf
      - rack
      - network_segment
      - vpc_prefix
      - spdm_attestation
      - ib_partition
      - nvlink_domain
      - extension_service

perObjectStateMetricsServiceMonitor:
  enabled: true
  interval: 60s       # slow scrape is sufficient
  scrapeTimeout: 25s
```

This creates:

- The application listener and container port
- A dedicated Kubernetes Service (`nico-api-object-metrics`)
- An optional ServiceMonitor with a slower scrape interval

If using `configFiles.nicoApiConfig` to replace the chart's bundled configuration, that
custom TOML must include the `[observability.per_object_state_metrics]` section explicitly.

### Scrape guidance

- **Interval:** 60-120 seconds is sufficient. Series change only on state transitions.
- **Same Prometheus:** Both endpoints must be scraped into the same Prometheus instance
  for joins to work.
- **Multi-replica caveat:** With `replicas > 1`, aggregate away the scrape instance before
  joining:

  ```text
  max by (object_type, object_id, state, substate) (...)
  ```

### Example queries

**Objects stuck beyond their SLA:**

```text
max by (object_type, object_id, state, substate)
    (time() - carbide_object_state_entered_timestamp_seconds)
  > on(object_type, object_id, state, substate) group_left()
    max by (object_type, object_id, state, substate)
        (carbide_object_state_sla_seconds)
```

**Objects requiring manual intervention:**

```text
max by (object_type, object_id, reason)
    (carbide_object_manual_intervention_required == 1)
```

**Join stuck machines with rack info:**

```text
(
  max by (object_type, object_id, state, substate)
    (time() - carbide_object_state_entered_timestamp_seconds{object_type="machine"})
    > 3600
)
  * on(object_type, object_id) group_left(rack_id, sku)
    topk by (object_type, object_id) (1,
      max by (object_type, object_id, rack_id, sku)
          (carbide_object_info)
    )
```

`topk` keeps one info series per object so conflicting replica traits cannot
break the join. Since info values are all `1`, selection among conflicting
traits is arbitrary and does not identify the newest traits.

For alerting rules using these metrics, see [alerts.md](alerts.md#5-per-object-alerting).

## 5. Dashboards

NICo ships six Grafana dashboards in the Helm chart at `helm/observability/dashboards/`.
Import these JSON files into your Grafana instance or enable the Helm chart's dashboard
provisioning.

| Dashboard | File | Use it for |
| --- | --- | --- |
| Site Overview | `nico-overview.json` | the at-a-glance operational view of one site |
| Site Detail | `nico-site-detail.json` | a deep per-subsystem view of one site |
| Fleet | `nico-fleet.json` | comparing several sites on one Prometheus |
| Object Lifecycle | `nico-lifecycle.json` | one object type's state machine in depth |
| API Performance | `nico-api-performance.json` | control plane request rate and latency |
| HW Health - BMC Performance | `nico-bmc-performance.json` | Redfish and BMC call behavior |

Site Detail and Fleet include metrics from every NICo scrape job. Use separate Kubernetes
dashboards for pod CPU, memory, restarts, and readiness.

### Site overview dashboard

The site overview (`nico-overview.json`) is the main operational dashboard showing fleet status at a glance:

**Service and site health** - API status indicator (READY/DOWN), running version with Git SHA,
unhealthy host count, DPU online and healthy counts. These stat panels give immediate
visibility into control plane and fleet health.

**Capacity** - Host and GPU availability gauges, resource pool utilization. Shows how much
headroom remains before new allocations fail.

**Tenancy and inventory** - Tenant allocation breakdown, managed entity counts. Useful for
capacity planning and understanding fleet composition.

**Host lifecycle states** - Current distribution of hosts across lifecycle states. Highlights
machines in transitional states that may need attention.

**Health alerts** - Unhealthy hosts broken down by probe type and classification. Shows
which health check is failing and what impact it has (PreventAllocations,
PreventHostStateChanges, etc.).

### Site detail dashboard

The site detail board (`nico-site-detail.json`) carries every NICo subsystem a site
operator needs when the overview shows a problem but not its cause.

On a central Prometheus datasource, select a **Site** to filter every panel by its
`forge_site` label across all NICo scrape jobs. The selector discovers sites from
NICo metrics, including serial console metrics, without requiring API metrics.
The default **All** includes every site and metrics without `forge_site`; leave it
selected for site-local datasources that do not expose that label. On a central
datasource, **All** combines sites rather than isolating one site.

**Service health** - API status, build version, open tracing spans, Postgres connection
pool and resource pool utilization. A pool at 100% utilization means new allocations from it fail.

**Capacity and tenancy** - Host and GPU totals split into usable and in-use, per-tenant
allocation, SKU and device-type breakdown, managed entity counts, and IP addresses per
prefix.

**Host lifecycle** - State distribution, above-SLA hosts, state-handler errors, entry
and exit rates, mean time in state, and reboot attempts during discovery boot.

**Host health** - Healthy percentage with maintenance and suppressed-alerting hosts
discounted, probe and classification breakdowns, operator overrides, hosts missing a
BIOS password, and rack, switch, and power shelf health.

**Network segments and VPC prefixes** - State distribution, above-SLA objects,
transitions, time in state, and handler errors for both object types.

**InfiniBand** - Fabric count, UFM version, fabric errors, insecure configuration,
UFM-visible ports and partitions, pkey mismatches, UFM write outcomes, monitor
iteration latency, and the partition state machine.

**NVLink partitioning** - Physical compared with logical partitions, NMX-C operation
latency and timeouts, applied changes, configuration apply delay, and switch
certificate expiry.

**State controller performance** - Processor and enqueuer iteration latency, task
enqueue, dispatch, completion, and requeue rates, per-state handler latency, and
database queries attributed to each controller.

**API requests** - Request and error rate by method, availability with and without
caller-fault statuses counted against it, latency percentiles and histogram, per-instance
request rate, and the admission control gate.

**Secrets and transport** - Vault call rate, success ratio, errors by status code and
token lifetime, Postgres secrets operations, inbound TLS handshakes, certificate
reloads, and outbound TCP connect outcomes.

**DPUs and firmware** - DPU report freshness and last reported health, failing health checks,
firmware and dpu-agent versions, DPU inventory component versions, and the DPU NIC and
host firmware update backlogs.

**Site explorer** - Whether exploration is enabled, last run status, endpoints explored
and the success rate, failures by reason, expected inventory not found, inventory
created, phase latency, BMC resets, and the preingestion pipeline.

**Hardware health service** - Monitored endpoints and entities, collector iteration
latency and failures, outbound call latency and errors by backend, and inventory refresh
age.

**Boot and network services** - PXE boot outcomes, DHCPv4 and DHCPv6 request and reply
rates, dropped requests, DNS negative cache, and DHCP certificate expiry.

**Serial console proxy** - BMC console connections tracked compared with healthy,
connected clients, and stream errors.

**Logs** - Log event rate by level and the noisiest NICo components at WARN and ERROR.

### Fleet dashboard

The fleet board (`nico-fleet.json`) compares sites on one Prometheus. Most panels group
by the `$site_label` variable; fleet-wide totals, such as Distinct API versions and the
Fleet BMC connection panels, aggregate across all sites.

On a central Prometheus fed by remote-write or federation, set `$site_label` to
`forge_site`: the NICo observability bundle sets that as each site's external label, and
Prometheus attaches external labels only when data leaves the server. Querying one site's
own Prometheus leaves `forge_site` empty, so set `$site_label` to `job` there; each panel
then shows one series per scrape job.

**Fleet summary** - Sites reporting, sites with the API down, managed hosts and GPUs,
above-SLA hosts, unhealthy hosts with and without an instance attached, and the number of
distinct API versions deployed.

**Capacity** - Fleet host and GPU occupancy, in-use and remaining-usable counts per site,
and tenant footprint across sites.

**Deployed versions** - API build per site, sites per build, and the dpu-agent, DPU
firmware and DPU inventory component version spread.

**Inventory and lifecycle** - Hosts, network segments and InfiniBand partitions managed
per site, with the stuck objects of each type.

**Host health** - Healthy percentage per site with maintenance and suppressed-alerting
hosts discounted, unhealthy hosts, failing probes, alert classifications, overrides,
hosts missing a BIOS password, and unhealthy DPUs.

**InfiniBand fabrics** - Fabrics, errors, insecure fabrics, UFM versions, and pkey
mismatches per site.

**API service level** - Availability, request and error rate, mean and p95 latency,
controller iteration latency, Vault availability, and warning and error log rate.

**Site explorer** - Hosts explored, managed hosts identified, failures, missing expected
inventory, serial number mismatches, and incomplete preingestions per site.

**Serial console proxy** - Connected BMC share, connection counts, and attached clients
per site.

### Object lifecycle dashboard

The object lifecycle board (`nico-lifecycle.json`) provides a deep dive
into state machine behavior for any object type (machines, network segments,
IB partitions). Uses an `$object_type` variable to switch between types.

**Current state** - Object count, objects above SLA, current handling errors. The "above SLA"
panel is key - any non-zero value indicates stuck objects.

**Objects by state** - Stacked area chart showing distribution over time. Helps identify
patterns (e.g., provisioning backlog during business hours).

**Above SLA by state** - Which specific states have stuck objects. Narrows investigation to
the failing transition.

**State-handler errors** - Error counts from controllers processing state transitions.
Indicates bugs or external service failures.

**Transitions and latency** - State entry rate (throughput), handler latency p95, time in
state before transition p95. Shows whether the system is keeping up with demand.

**Controller work rate** - Iteration rate and latency for the state controller loop. High
latency here suggests database or processing bottlenecks.

### API performance dashboard

The API performance dashboard (`nico-api-performance.json`) tracks
control plane health and performance metrics:

**Request summary** - API status, request rate, p95 latency, gRPC error rate. Top-level
indicators for SLO monitoring.

**Requests by method and status** - Stacked time series of requests per second, grouped
by gRPC method and status code. Shows traffic volume and error responses by method.

**Request latency** - The summary p95 and the p50/p95/p99 latency time series aggregate
requests across all methods matching the selected job filter; they do not show
per-method latency.

**Database** - Queries per second, time per request, connection pool utilization. Database
contention is a common cause of API slowdowns.

**Vault and transport** - Vault request rates, token refresh timing, TLS connection counts.
Catches secret management issues before they cause auth failures.

### BMC performance dashboard

The BMC performance dashboard (`nico-bmc-performance.json`) covers the Redfish calls the
hardware-health service makes, broken down by machine, BMC address, request path, and BMC
model: availability, error counts and latency. Use it when hardware operations are slow
or failing and you need to know whether the BMCs or NICo are responsible.

### Deploying dashboards

**Option A: Helm provisioning (recommended)**

Enable dashboard provisioning in your Helm values. The chart creates one ConfigMap
per dashboard, which Grafana's sidecar picks up automatically:

```yaml
grafanaDashboards:
  enabled: true
  namespace: monitoring        # Where Grafana runs
  folder: NICo                 # Grafana folder name
  labels:
    grafana_dashboard: "1"     # Matches kube-prometheus-stack default
```

The target namespace must exist and the Grafana sidecar must watch it. For kube-prometheus-stack,
configure `grafana.sidecar.dashboards.searchNamespace` if Grafana is in a different namespace.

**Option B: Manual import**

Download the JSON files from `helm/observability/dashboards/` and import via Grafana UI
(Dashboards -> Import -> Upload JSON file). Set the Prometheus datasource when prompted.

Each dashboard provides variables for datasource selection and metric prefix customization.
The `metric_prefix` dashboard variable defaults to `carbide`, without a trailing underscore.
Dashboard expressions add the separator: `${metric_prefix}_api_ready` becomes
`carbide_api_ready`. Entering `carbide_` instead produces `carbide__api_ready`, which does not
match the emitted metric. If your site uses `alt_metric_prefix`, set the dashboard variable
to the alternative prefix without its trailing underscore.

## 6. Troubleshooting

### Missing metrics

If a component's metrics aren't appearing in your backend, first verify the endpoint works:

```bash
kubectl port-forward -n nico-system svc/nico-api-metrics 1080:1080
curl -s http://localhost:1080/metrics | head -20
```

If this fails, check pod status (`kubectl get pods -n nico-system`) and logs. If it succeeds,
the issue is in collection - check OTel Collector logs for scrape errors or export failures:

```bash
kubectl logs -n monitoring -l app.kubernetes.io/name=opentelemetry-collector | grep -i error
```

Common causes: ServiceMonitor labels don't match, scrape config namespace wrong, network
policy blocking scrape, exporter authentication failure.

### High cardinality

If your metrics backend is growing rapidly or queries are slow, you may have high-cardinality
metrics. Hardware telemetry (`/telemetry` endpoint) is the most common culprit due to
per-sensor labels.

Solutions:

- Disable telemetry scraping if not needed
- Add recording rules to aggregate before storage
- Filter high-cardinality labels in the collector

### Stale metrics

If metrics show old values, check that the scrape target is healthy and the endpoint isn't
hanging. Use `kubectl describe servicemonitor` to verify scrape configuration. If endpoints
are slow to respond, increase scrape timeout - but keep it at or below the scrape interval
(e.g., `scrape_interval: 30s` with `scrape_timeout: 25s`).

## 7. References

- [NICo Helm charts](https://github.com/dsx-ai-factory/infra-controller/tree/main/helm/charts) - ServiceMonitor configs, metrics ports
- [NICo Grafana dashboards](https://github.com/dsx-ai-factory/infra-controller/tree/main/helm/observability/dashboards) - JSON dashboard files
- [Full metrics reference](core_metrics.md) - Auto-generated list
- [OpenTelemetry Collector Helm chart](https://opentelemetry.io/docs/platforms/kubernetes/helm/collector/)
- [Prometheus receiver](https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/main/receiver/prometheusreceiver)
