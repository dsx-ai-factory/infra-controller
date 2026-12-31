# Monitoring and Health

This page covers monitoring and health workflows for NICo sites after
deployment: hardware health, DPU health, aggregate host health, health
overrides, Prometheus scraping, Grafana dashboards, and Loki queries.

Use aggregate host health as the starting point for operational decisions. NICo
combines hardware health, DPU health, validation and discovery checks, rack
health, and health overrides into a single host-level result. Component health
explains which source is responsible for the aggregate result.

Use this page as the entry point for health triage. It gives the primary
inspection path, commands, metrics, dashboards, and log queries needed to start
an investigation. For subsystem-specific behavior, follow the linked hardware,
DPU, health aggregation, and classification references rather than treating this
page as a replacement for those manuals.

For reference, see:

- [Health Checks and Health Aggregation](../architecture/health_aggregation.md)
- [Health Probe IDs](../architecture/health/health_probe_ids.md)
- [Health Alert Classifications](../architecture/health/health_alert_classifications.md)
- [Redfish Workflow](../architecture/redfish_workflow.md)
- [Leak Detection and Handling](leak-detection-handling.md)

## Health Sources

NICo builds health from health reports. A health report contains successes and
alerts from a reporting source. Common health sources are:

| Source | What it reports |
|---|---|
| Hardware health | BMC and Redfish hardware state, including sensors, chassis status, and leak-related signals when configured. |
| DPU agent | DPU service health, DPU networking health, BGP state, DHCP service health, and agent heartbeat. |
| Validation and discovery | SKU validation, host validation, endpoint discovery, and inventory checks. |
| Rack health | Rack-level health input when rack health reporting is configured. |
| NVLink domain health | NMX-C controller health for an NVLink domain when domain health reporting is configured. |
| Health overrides | Manual or service-created health reports used for maintenance, repair, validation, or other controlled workflows. |

Each alert has an ID, an optional target, a message, a start time, and one or
more classifications. Classifications define operational impact. For example,
`PreventAllocations` blocks new allocations while the alert is active, and
`ExcludeFromStateMachineSla` excludes the host from state-machine SLA
evaluation.

## Rack and Tray Health Snapshots

Rack and tray list and detail responses expose Core aggregate health in the
nullable `health` field. Rack responses also expose component health when
`includeComponents=true`. These values are Flow inventory snapshots, not live
Core reads, so their freshness follows the inventory synchronization interval.
Before the first successful synchronization, or when Core successfully reports
no aggregate health, the field is `null`. A failed refresh or an omitted object
preserves the last snapshot; an explicitly empty report clears it.

Use the [Rack](api:GET/v2/org/:org/nico/rack) and
[Tray](api:GET/v2/org/:org/nico/tray) inventory endpoints for these snapshots.
For leak-specific fields and their location in responses, see
[Leak Detection and Handling](leak-detection-handling.md#health-reporting-and-allocation-protection).

## Hardware Health Monitoring

NICo monitors hardware through the hardware health service. The Helm chart is
`nico-hardware-health`.

The service discovers BMC endpoints from NICo and queries them through Redfish.
It monitors host BMCs, DPU BMCs, and configured switch or power-shelf BMCs. The
primary monitoring path is sensor collection. Additional collectors can gather
entity metrics (see [Hardware Entity Metrics](#hardware-entity-metrics)),
[drive health](#drive-health), firmware, log, NMX-T, NMX-C, NVUE REST, and
leak-related data when configured.

### Helm Configuration

`nico-hardware-health` is a core component of the umbrella chart and is
always installed; it has no `enabled` toggle.

Enable metrics scraping with its ServiceMonitor:

```yaml
nico-hardware-health:
  replicas: 1

  serviceMonitor:
    enabled: true
    interval: 30s
    scrapeTimeout: 25s
```

By default, the chart exposes hardware health metrics on port `9009`. Log
collection is disabled by default:

```yaml
env:
  NICO_HEALTH__COLLECTORS__LOGS__ENABLED: "false"
```

Enable log collection only through the target site's deployment values.

#### Configuration File

The chart can provide hardware health settings as a TOML file instead of
environment variables. Set `config` to the TOML text:

```yaml
nico-hardware-health:
  config: |
    [collectors.telemetry]
    fetch_interval = "5m"

    [sinks.otlp]
    enabled = true

    [[sinks.otlp.targets]]
    endpoint = "http://<otlp-collector>:4317"
    batch_size = 256
    flush_interval = "2s"
    queue_capacity = 2097152
    max_concurrent_exports = 1024
```

With `--set-file`, Helm reads the text from a file instead:

```bash
helm upgrade <release> <chart> --reuse-values --set-file nico-hardware-health.config=hardware-health.toml
```

When `config` is not empty, the chart creates a ConfigMap named
`<name>-config` from the text, mounts it at
`/etc/nico-hardware-health/config.toml` in every pod, and passes that path to
the service as its first argument. The pods restart when the text changes. An
empty `config`, the default, creates no ConfigMap and passes no path. The chart
rejects a value that is not a string, and it rejects an `extraVolumes` entry
named `hardware-health-config`, the name of the volume it adds. A TOML syntax
error or an invalid value stops the service at startup, and the pod log shows
the error. A misspelled key can be ignored without an error, so confirm the
effective settings in the `config` field of the `Started carbide-hw-health` log
line.

When you set `shutdown_timeout` in the file, set the chart's
`terminationGracePeriodSeconds` to a larger value. For example, for
`shutdown_timeout = "45s"`, set `terminationGracePeriodSeconds: 60`. Helm's
render-time validation does not check the timeout in the TOML file.

Environment variables override the file. The chart sets
`NICO_HEALTH__COLLECTORS__LOGS__ENABLED` and
`CARBIDE_HEALTH__SINKS__PROMETHEUS__ENABLED` in `env` by default, so those two
settings in the file have no effect until you remove the corresponding
`env` keys. Set each key you want to remove to `null` in the site's Helm
values.

```yaml
nico-hardware-health:
  env:
    NICO_HEALTH__COLLECTORS__LOGS__ENABLED: null
    CARBIDE_HEALTH__SINKS__PROMETHEUS__ENABLED: null
```

The chart sets the shard variables when `config` is set, so `shard` and
`shards_count` in the file have no effect. With `shards` at `1`, the pod runs
as shard `0` of `1`. The exception is an `env` that sets both a shard,
`NICO_HEALTH__SHARD` or `CARBIDE_HEALTH__SHARD`, and a shard count,
`NICO_HEALTH__SHARDS_COUNT` or `CARBIDE_HEALTH__SHARDS_COUNT`, in any letter
case. The chart then adds no shard variables. Rendering fails when `env` sets
only one of the two. A build without the `NICO_HEALTH__` prefix reads only the
`CARBIDE_HEALTH__` names, so set both under that prefix for such a build. With
`shards` above `1`, each pod gets its own shard. An environment variable for a
list setting replaces the whole list in the file. For example, when `env` sets
`CARBIDE_HEALTH__SINKS__OTLP__TARGETS`, the service ignores every
`[[sinks.otlp.targets]]` table in the file. Remove that variable from `env`
when you move the targets to the file. Refer to
`crates/health/example/config.example.toml` for the available settings.

#### Sensor Selection

Set the sensor path list as a string in the site's Helm values. The same list
applies to every BMC that the hardware health service monitors. Before rollout,
verify the patterns against the sensor paths for each BMC type at the site.

```yaml
nico-hardware-health:
  env:
    NICO_HEALTH__COLLECTORS__SENSORS__INCLUDE_SENSOR_PATHS: '["/redfish/v1/Chassis/*/Sensors/*Power*"]'
```

Apply the values to roll out new hardware health pods. The `NICO_HEALTH__`
value takes precedence over the equivalent `CARBIDE_HEALTH__` value and the
TOML setting. When a nonempty list matches no sensors on a BMC, hw-health skips
sensor reads on that BMC and logs the following warning when it enters that state.

```text
Sensor path patterns matched no sensors. Skipping sensor reads
```

Set the list to `'[]'` to restore full sensor polling. See
[pattern matching and health-report behavior](../architecture/redfish_workflow.md#sensor-collection).

#### Hardware Health Shards

By default, one pod polls every BMC endpoint of the site. Run the service as
shards on a site that has more endpoints than one pod can poll. Each shard pod
then polls only its share of the endpoints.

Set `shards` to the number of pods:

```yaml
nico-hardware-health:
  shards: 3
```

Set `shards` to a whole number from `1` through `2147483647`. The chart also
accepts a quoted decimal integer such as `"3"`. The default, a missing value,
and `null` each select one shard.

With `shards` at `1`, the chart renders a Deployment. With `shards` above `1`,
the chart renders a StatefulSet with the same name in place of the Deployment:

- The StatefulSet has one pod for each shard, uses the `nico-hardware-health`
  Service as its `serviceName`, and sets `podManagementPolicy` to `Parallel`.
- The chart sets `NICO_HEALTH__SHARDS_COUNT` and `CARBIDE_HEALTH__SHARDS_COUNT`
  to the value of `shards`. Both names are set because builds without the
  `NICO_HEALTH__` prefix, such as release 2.4, read only the `CARBIDE_HEALTH__`
  names.
- Each pod takes its shard number from the ordinal at the end of its pod name,
  for example `2` for `nico-hardware-health-2`. The pod starts the service with
  that number in `NICO_HEALTH__SHARD` and `CARBIDE_HEALTH__SHARD`. A pod whose
  name does not end in a number exits with an error.

Racks are the unit of placement. The service assigns every endpoint of a rack
to the same pod. It assigns an endpoint without a rack ID individually.

Rendering fails in the following cases:

- `shards` is outside the supported range or fails integer validation.
- `shards` is above `1` and `replicas` is not `1`. The chart runs one pod for
  each shard, so `replicas` cannot add pods.
- `shards` is above `1` and `env` sets `POD_NAME` or a chart-managed shard setting.
  The service treats `NICO_HEALTH__SHARD`, `NICO_HEALTH__SHARDS_COUNT`,
  `CARBIDE_HEALTH__SHARD`, and `CARBIDE_HEALTH__SHARDS_COUNT` case-insensitively.
- `shards` is `1`, `config` is set, and `env` sets a shard without a shard
  count or a shard count without a shard. Refer to
  [Configuration File](#configuration-file).

With `shards` at `1`, the chart applies neither the `replicas` check nor the
check for `POD_NAME` and chart-managed shard settings.

Change the number of shards only through the `shards` value. A change restarts
every pod and moves racks between pods, because the service assigns a rack by a
hash of its ID modulo the number of shards. The StatefulSet replaces its pods
one at a time. Until the last pod has restarted, the pods run with different
shard counts, and a rack can be polled by two pods or by none. A change between
`1` and a larger number replaces the Deployment with the StatefulSet, or the
StatefulSet with the Deployment. Do not use `kubectl scale` on the StatefulSet.
It changes the number of pods without changing `NICO_HEALTH__SHARDS_COUNT`, so
either some racks have no pod or a new pod fails to start.

When a node becomes unreachable, Kubernetes can leave its StatefulSet pod in
place. The old collector might still be polling and reporting. If you suspect
a network partition, restore connectivity or wait for the node to reconnect.
Before manually releasing the shard ordinal, confirm that the old collector
has stopped or that the node is fenced from both the BMCs and the reporting
service. Delete the Node object only after confirming the node is permanently
out of service. Reserve force deletion of the pod for recovery after that
safety check. With `shards` at `1`, the Deployment can start a replacement pod
on another node.

Shards divide the collection work, not endpoint discovery. Each shard fetches
the full endpoint list from its configured discovery sources, including
`nico-api` when enabled, and then selects its share for collection. Rate limits
such as `CARBIDE_HEALTH__RATE_LIMIT__BUCKET_BURST` apply separately to each pod.

Enable the operational `serviceMonitor` or configure an equivalent scrape of
`/metrics` on every shard pod. Run the checks after the rollout has converged.
Select one site and one Hardware Health deployment with one scrape observation
per pod. The examples use `site-a` and the `nico-hardware-health` job. Replace
those labels with the values from your targets. On a site-local Prometheus
that lacks the external `forge_site` label, omit that matcher.

Use these signals to check shard assignment and detect duplicate sensor collection.

- At startup, each pod logs `Started carbide-hw-health`. Check `shard` and
  `shards_count` in the `config` field. All pods must report the configured
  `shards_count`, and every ordinal from `0` through `shards_count - 1` must
  appear exactly once among the current pods.
- In each discovery pass, a pod logs `Discovered and sharded BMC endpoints`
  with `endpoint_count`, the number of endpoints that it keeps. A pod that
  keeps no endpoint logs `No endpoints assigned to this shard` instead.
- The gauge `carbide_hardware_health_discovery_endpoints` reports, for each
  pod, the number of fetched endpoints with `status="discovered"` and the
  number of kept endpoints with `status="sharded"`. After all shards
  successfully discover the same endpoint list, compare the total assigned
  count with the discovered count. The two counts should match. This aggregate
  check can miss a duplicated endpoint offset by a missing one.

  ```promql
  sum(carbide_hardware_health_discovery_endpoints{forge_site="site-a", job="nico-hardware-health", status="sharded"})
  ```

  ```promql
  max(carbide_hardware_health_discovery_endpoints{forge_site="site-a", job="nico-hardware-health", status="discovered"})
  ```

- Each sensor collector exports `carbide_hardware_health_monitored_entities`
  with the label `endpoint_key`. With one observation per pod, the following
  query lists endpoint keys that have a sensor collector on more than one pod.
  An empty result is expected. This check covers only endpoints that run a
  sensor collector.

  ```promql
  count by (endpoint_key) (
    carbide_hardware_health_monitored_entities{forge_site="site-a", job="nico-hardware-health", collector_type="sensor_collector"}
  ) > 1
  ```

These metric names use the default metric prefix `carbide_hardware_health`.

With one site selected, the **active endpoints** series in the **Monitored
endpoints and entities** panel shows the largest active-endpoint count reported
by any shard pod. For the site total after rollout, sum
`carbide_hardware_health_active_endpoints` across that deployment, selecting
one observation per shard pod. Use the target labels your scrape path provides,
such as `pod` or `instance`.

### Hardware Health Service Configuration

The hardware health service config example,
`crates/health/example/config.example.toml`, documents endpoint discovery,
sinks, rate limits, collectors, processors, and metrics.

Production endpoint discovery uses the NICo API source. The checked-in
hardware-health example config currently names that source
`[endpoint_sources.nico_api]`:

```toml
[endpoint_sources.nico_api]
root_ca = "/var/run/secrets/spiffe.io/ca.crt"
client_cert = "/var/run/secrets/spiffe.io/tls.crt"
client_key = "/var/run/secrets/spiffe.io/tls.key"
api_url = "https://nico-api.nico-system.svc.cluster.local:1079"
```

Static BMC endpoints use a shared credentials file for local, mock, or special deployments:

```toml
[endpoint_sources]
static_credentials_file = "/run/secrets/bmc/credentials.json"

[[endpoint_sources.static_bmc_endpoints]]
ip = "10.0.0.1"
port = 443
mac = "aa:bb:cc:dd:ee:ff"
credentials_profile = "bmc"
labels = { site = "rno-dev7", cluster = "cluster-01", environment = "development" }
```

Static endpoints reject inline `username` and `password` fields. Move those
values into the shared file and select a profile, or supply a per-MAC override.
The JSON file contains optional `profiles` (named username/password sets) and
`overrides` (partial credentials keyed by MAC, ignoring letter case). Each field
uses the per-MAC override first, then the explicitly selected profile; there is
no default profile. A username must resolve; passwords are optional.

Replace the file atomically. File events and 60-second polling reload the cached
credentials; failed reloads retain the last valid snapshot. Collectors refresh
credentials after authentication fails. Target lists and profile selections in
the main configuration still require a restart.

Configure direct switch host endpoints separately when desired:

```toml
[[endpoint_sources.static_switch_host_endpoints]]
ip = "10.0.1.2"
port = 443
mac = "11:22:33:44:55:77"
credentials_profile = "switch"
switch = { serial = "SN-SWITCH-HOST-001", is_primary = true }
```

This list is optional. Each entry requires `switch` metadata. The
`endpoint_role` field defaults to `host`, and only `host` is accepted in this
list. Switch host entries under `static_bmc_endpoints` use the same `host`
default when `endpoint_role` is omitted. MAC addresses must be unique across both static lists.

For a switch host entry, `port` selects the NVUE REST HTTPS port and defaults
to `443`. The gNMI and NMX-C ports use the global
`collectors.nvue.gnmi.gnmi_port` and `collectors.nmxc.grpc_port` settings,
respectively. NMX-T uses its fixed port `9352`.

Static endpoints can define up to 32 custom telemetry labels. Label names must
match `[a-zA-Z_][a-zA-Z0-9_]*`. Names owned by the health service, such as
`machine_id`, `system_uuid`, `endpoint_ip`, and `collector_type`, are reserved.
Custom labels are exported as Prometheus labels and OTLP resource attributes,
as a `labels` object in JSONL logs, and as a structured map in tracing events.

Collector defaults from the example config:

| Area | Parameter | Example value | Meaning |
|---|---:|---|---|
| Redfish | `bmc_request_concurrency` | `4` | Maximum number of concurrent Redfish operations per BMC. |
| Rate limiting | `bucket_burst` | `200` | Burst size for outbound requests. |
| Rate limiting | `bucket_replenish` | `"35ms"` | Token replenish interval. |
| Sensor collector | `sensor_fetch_interval` | `"1m"` | Sensor polling cadence. |
| Sensor collector | `rediscover_interval` | `"5m"` | Sensor inventory rediscovery cadence. |
| Sensor collector | `state_refresh_interval` | `"30m"` | Broader BMC state refresh cadence. |
| Sensor collector | `include_sensor_thresholds` | `true` | Export critical-threshold metric attributes and reading-range series. |
| Sensor collector | `include_sensor_paths` | `[]` | Select sensor paths to poll. See [Sensor Selection](#sensor-selection). |
| Entity discovery | `refresh_interval` | `"5m"` | Redfish entity inventory rediscovery cadence. |
| Entity discovery | `discovery_concurrency` | `1` | Concurrent endpoint identity resolutions. |
| Entity metrics collector | `fetch_interval` | `"2m"` | Entity metrics polling cadence. |
| Firmware collector | `firmware_refresh_interval` | `"30m"` | Firmware refresh cadence. |
| Manager collector | `poll_interval` | `"5m"` | Redfish Manager polling cadence. Runs for power-shelf endpoints and, when resource-status processing is enabled, generic Redfish endpoints. |
| Logs collector | `mode` | `"sse"` | Preferred BMC log collection mode. |
| NMX-C collector | `grpc_port` | `9370` | Switch-host NMX-C gRPC endpoint port. |
| NMX-C collector | `heartbeat_rate` | `30` | Subscribe heartbeat for NMX-C `DomainStateInfo` updates. |
| NMX-C collector | `connect_timeout` | `"10s"` | TCP connect timeout for the NMX-C gRPC endpoint. |
| NMX-C collector | `rpc_timeout` | `"10s"` | Timeout for NMX-C Hello, Subscribe, and initial Subscribe acknowledgement. |
| NMX-T collector | `scrape_interval` | `"1m"` | Switch telemetry scrape cadence. |
| NVUE REST collector | `poll_interval` | `"1m"` | NVUE REST polling cadence. |
| Leak detector collector | `aggregate_detector_ids` | `["leakage_aggr"]` | Exact Redfish IDs of aggregate leak detectors. Aggregates are ignored when their chassis exposes individual detectors. If the chassis exposes only aggregates, all are reported. `[]` reports every detector. |
| Leak processor | `minimum_alerts_per_report` | `1` | Leak alert threshold for health reports. |
| Rack leak processor | `leaking_tray_threshold` | `2` | Rack-level leak threshold. |
| Metrics | `endpoint` | `"0.0.0.0:9009"` | Explicit IPv4 listener override. The binary default is `[::]:9009` (dual-stack with IPv4 fallback when IPv6 socket setup is unavailable). [NICo Metrics](../observability/metrics.md#metrics-services-and-ipv6) describes configuration precedence. |
| Metrics | `prefix` | `"carbide_hardware_health"` | Hardware-health metric prefix. |

NMX-C connects directly to eligible primary switch-host gRPC endpoints whose
switch config has NMX-C enabled; it does not use BMC or NICo API TLS material.
For static switch-host endpoints, `switch.nmxc_enabled` controls this target
eligibility after the `endpoint_role = "host"` and `is_primary = true` checks;
it defaults to `switch.is_primary` when omitted.
NMX-C notifications emit log events for tracing, log-file, and OTLP log sinks.
With `[collectors.nmxc]` and `[sinks.nvlink_domain_health_report]` enabled,
supported `DomainStateInfo` controller health states also produce NVLink domain
health reports. Both settings are disabled by default. Configuration validation
rejects enabling the sink with `[collectors.nmxc.schema_override]`. See
[NVLink Domain Health Reports](./nvlink-domain-health-reports.md) for state
mapping, identity checks, report persistence, and configuration behavior.

NMX-C collection uses plaintext gRPC over HTTP/2. TLS, certificate
bypass, custom certificate loading, and mTLS are intentionally separate scope; do not model them with the NICo API SPIFFE certificate fields.

### BMC Proxy

The full Helm example enables `nico-bmc-proxy`, the authenticating proxy for BMC
Redfish access. The proxy chart exposes proxy traffic on port `1079` and metrics
on port `1080`.

Example proxy settings:

```toml
listen = "[::]:1079"
metrics_endpoint = "[::]:1080"
allowed_principals = ["spiffe-service-id/nico-api", "spiffe-service-id/nv-dps"]
```

The BMC proxy ServiceMonitor follows the same `serviceMonitor.enabled`,
`interval`, and `scrapeTimeout` pattern as other NICo services.

### Sensor Alerts

Hardware sensor alerts are derived from BMC-reported health, sensor readings,
and thresholds. Sensor classifications include:

| Classification | Meaning |
|---|---|
| `SensorWarning` | Sensor crossed a caution threshold. |
| `SensorCritical` | Sensor crossed a critical threshold. |
| `SensorFailure` | Sensor value is outside the valid range or otherwise invalid. |

If numeric threshold data indicates a problem but the BMC reports the sensor as
healthy, NICo treats the sensor as healthy. In that case the BMC health state is
the authority.

### Drive Health

The drive health collector reports failed drives that a machine's BMC exposes
through Redfish. It is **disabled by default**. To enable it, add this section
to the hardware health service config:

```toml
[collectors.drive_health]
interval = "5m"
```

Keep `[sinks.health_report]` enabled so the service can submit machine health
reports to NICo. The service rejects an enabled collector if the sink is
disabled or the interval is zero. If omitted, `interval` defaults to `"5m"`.
For Helm deployments that use environment variables, set
`NICO_HEALTH__COLLECTORS__DRIVE_HEALTH__ENABLED` to `"true"` in the chart's `env`
map. Environment settings override the TOML file.

The collector uses the shared Redfish entity inventory. It starts entity
discovery on machine BMCs even when sensor and entity metrics collection are
disabled. Its `interval` controls how often it evaluates that inventory, not how
often the BMC is polled. Entity discovery refreshes it separately at
`collectors.discovery.refresh_interval` (default `"5m"`).

A discovered drive raises an alert if Redfish reports `StatusIndicator = Fail`
or `Status.State = Disabled`. The collector ignores entries with
`Status.State = Absent` or `Protocol = USB`, even if they report a failure
indicator. `Status.Health` and `FailurePredicted` do not trigger alerts.

In [component health](#inspect-current-health), look for
`hardware-health.drive-health` and the
[`DriveHealth` probe](../architecture/health/health_probe_ids.md#drivehealth).
Drive alerts are informational and do not block allocations. When a later
report no longer includes an alert for a drive, NICo clears that alert. If the
inventory is not ready or contains no drives, the collector sends no report,
not an all-clear.

### Hardware Entity Metrics

Beyond sensors, BMCs expose scalar values on Redfish `*Metrics` resources —
error counters, throttle durations, bandwidth utilization, power figures — that
have no sensor backing. The entity metrics collector polls these and exports
them as Prometheus series.

The entity metrics collector is **disabled by default**. Add the `[collectors.metrics]`
section to the hardware health service config to enable it:

```toml
[collectors.metrics]
fetch_interval = "2m"     # default
```

What it collects, per entity type discovered on the BMC:

| Redfish source | Examples |
|---|---|
| `ProcessorMetrics` | Core/other error counters, PCIe error counters (fatal, non-fatal, correctable, replay, NAK, bad TLP/DLLP), power/thermal throttle durations, bandwidth, frequency, temperature, consumed power, core voltage. |
| `MemoryMetrics` | Corrected volatile/persistent errors, current-period and lifetime ECC counters, dirty shutdowns, bandwidth, operating speed, capacity utilization. |
| `DriveMetrics` | Correctable/uncorrectable read and write I/O errors, bad blocks, power-on hours, read/write volume. |
| `PowerSupplyMetrics` | Input voltage/current/power, output power, energy, frequency, temperature, fan speed. |

The entity metrics collector skips sensor-backed values that carry a Redfish
`DataSourceUri`. The sensor collector exports valid readings as `hw_sensor`
series. Sensors excluded by `include_sensor_paths` are absent from both
collectors' outputs.

The entity metrics collector exports gauges named
`{prefix}_hw_metric_{metric_type}_{unit}`. With the default
`carbide_hardware_health` prefix, examples include:

```text
carbide_hardware_health_hw_metric_correctable_core_errors_count
carbide_hardware_health_hw_metric_pcie_fatal_errors_count
carbide_hardware_health_hw_metric_bandwidth_percent
carbide_hardware_health_hw_metric_input_power_watts
```

Readings classified as cumulative counters also export a
[counter alias](https://github.com/dsx-ai-factory/infra-controller/issues/7902) named
`{prefix}_hw_metric_{metric_type}_{unit}_total` when the value is finite and
nonnegative. The alias appends `_total` to the gauge name. For example, the
PCIe correctable error count exports the following gauge and counter:

```text
carbide_hardware_health_hw_metric_pcie_correctable_errors_count
carbide_hardware_health_hw_metric_pcie_correctable_errors_count_total
```

Within each sink, the gauge and its counter alias expose the same labels
and absolute hardware reading. Repeated polls do not add readings together.
If the source resets from 13 to 2, both series report 2 after collection.
Readings classified as gauges, and negative or non-finite counter readings,
export only the gauge. Processor core error counts and drive bad-block counts,
for example, are gauges.

On the `/telemetry` Prometheus endpoint, series carry entity labels (`processor_id`,
`memory_id`, `drive_id`, `powersupply_id`, `system_id`, `model`, ...) plus the
standard identity labels added by the sink (`machine_id`, `endpoint_ip`,
`serial_number`, `rack_id`, ...), with `collector_type="metrics_collector"`.
The Prometheus sink rejects an incoming sample, including its alias, and logs a
warning if label names collide after normalization to Prometheus label names.
This includes collisions between sample labels, custom endpoint labels, and
identity labels supplied by the sink.

The OTLP sink (`[sinks.otlp]`) uses the same metric names and absolute readings.
It exports gauge names as `Gauge` metrics and counter aliases as `Sum`
metrics with cumulative temporality and `is_monotonic = true`.

The OTLP sink puts identity context in resource attributes and adds standard
identity labels and custom endpoint labels to each data point. If a sample
label's normalized Prometheus name matches an added context label, the data
point keeps the sample label and omits the conflicting context label. This
precedence does not change resource attributes.

If your backend uses data point attributes as series labels, those identity and
custom labels are available without converting resource attributes, subject to
this precedence. A backend configured to also convert resource attributes into
series labels can expose additional names such as `switch_serial_number`
alongside `serial_number`.

A counter point's `start_time_unix_nano` identifies the source accumulation
start when valid source metadata is available. The OTLP sink sets each point's
`time_unix_nano` to the batch export time and preserves it across request
splitting and retries. A missing start, a start before the Unix epoch, a start
later than that point timestamp, or a start that does not fit in Unix
nanoseconds is encoded as `0`, meaning unknown. A lower reading, collector
startup, or reconnection does not establish a source accumulation start.

Redfish `LifetimeStartDateTime` supplies the start for memory lifetime errors,
drive I/O errors, and `DriveMetrics.PowerOnHours`. The drive power-on reading is
in hours. Inline `PowerSupplyMetrics.EnergykWh.Reading`, measured in
kilowatt-hours, uses `SensorResetTime`. This energy metric does not use
`Sensor.LifetimeReading` or `Sensor.LifetimeStartDateTime`.

The separate NVUE gNMI collector (`[collectors.nvue.gnmi]`) applies the same
gauge and alias rules to seven OpenConfig interface counters and 10 InfiniBand
port counters under `/infiniband/state/counters/port/*`. Its aliases use
`{prefix}_nvue_gnmi_interface_{name}_{unit}_total`, for example
`{prefix}_nvue_gnmi_interface_in_packets_count_total` for `in-pkts`.
The generated [Core metrics catalogue](../observability/core_metrics.md) lists
hardware metric names, types, and descriptions.

The seven OpenConfig counters are `in-errors`, `out-errors`, `out-discards`,
`in-octets`, `out-octets`, `in-pkts`, and `out-pkts`. They use `last-clear` from
the same interface and streaming subscription. A known start requires a
positive metadata notification timestamp, no earlier than `last-clear`, and a
counter notification timestamp no earlier than the metadata notification.
These are source notification times; OTLP points use the batch export time.
Without valid metadata for the observation, the emitted start is unknown. Each
new streaming subscription attempt, including a reconnect, clears retained
starts. Source deletions covering the metadata can invalidate it. Starting a
reconciliation snapshot does not clear starts. A completed snapshot can
invalidate an interface's start if its telemetry disappeared. InfiniBand port
counter aliases have unknown starts.

With `collectors.nvue.gnmi.paths.interface_paths` set, the collector requests
only mapped metric leaves and does not request `last-clear`. Selecting
`state/counters/last-clear` in this list fails when the collector starts.
Unrequested metadata received on that same stream can still supply a valid
start.

Entity discovery runs as its own periodic task (`[collectors.discovery]`,
always on) that walks each BMC's Redfish Systems and Chassis trees and
publishes an inventory snapshot; the metrics collector only reads that
snapshot. Until the first discovery pass completes, the metrics collector
emits nothing.

### OTLP Ingress and Egress Rates

The hardware health service exposes ingress and acknowledged egress counters on
its `/metrics` endpoint. Each counter has a `target` label containing the
configured OTLP endpoint and a `signal` label with the value `logs` or `metrics`.
Each configured target exposes both counters for both signals, including when
the target is idle. The counters are cumulative and reset to zero when the
service restarts. Their names are fixed and do not use `metrics.prefix`.

| Counter | Meaning |
| --- | --- |
| `carbide_health_otlp_ingress_records_total` | Log records or metric samples accepted into a target queue, including replacements and insertions that evict an older entry. |
| `carbide_health_otlp_egress_records_total` | Log records or metric data points acknowledged by the receiver, excluding explicit partial-success rejections. |

For `metrics`, each sample with a counter alias contributes two data points to
the request: the `Gauge` and the cumulative `Sum`. Other samples contribute one
gauge point. Ingress counts one input sample for each accepted reading, before
this expansion.

Notifications marking collection start, collection end, or collector removal
are not queued and do not count as ingress. Sending the same record to multiple
targets increments ingress once for each target. Failed attempts do not count
as egress; successful retries and split requests count only their acknowledged
records.

Partial-success responses are not retried. If the receiver reports a negative
rejection count or rejects more records or data points than the request contains,
the service logs a warning and does not increment egress for that response.

Calculate ingress in records per second:

```promql
sum by (target, signal) (
  rate(carbide_health_otlp_ingress_records_total[5m])
)
```

Calculate acknowledged egress in records per second:

```promql
sum by (target, signal) (
  rate(carbide_health_otlp_egress_records_total[5m])
)
```

Both queries sum rates across service instances with the same target and signal.
The units are log records per second for `logs`. For `metrics`, ingress measures
input samples per second, while egress measures acknowledged data points per
second. The `[5m]` range averages each rate over five minutes.
Add scrape-label selectors to restrict either query to a specific instance.

Counter aliases can make metric egress exceed ingress. Samples removed from
the queue but awaiting export form a staged metrics batch. Replacements in the
queue or this batch, capacity evictions, receiver rejections, export failures,
and staged or in-flight samples also affect the difference. Subtracting the
rates does not measure queue growth.

Compare the rates with `carbide_health_otlp_queue_depth`,
`carbide_health_otlp_queue_dropped_total`, and
`carbide_health_otlp_export_failures_total`, plus the replacement counters
`{prefix}_otlp_sink_replaced_total` and
`{prefix}_otlp_sink_metrics_replaced_total`, where `{prefix}` is `metrics.prefix`.
For metrics, queue depth, queue replacements, and capacity drops count input
entries before alias expansion. Queue depth excludes staged and in-flight
batches. Before export, a newer reading can also replace the same series in a
staged metrics batch. The superseded reading contributes ingress but no egress,
and it does not increment either queue replacement counter.

Egress measures receiver acknowledgment, not unique delivery or downstream
storage: a receiver can accept a request whose response is lost before a retry.

### Hardware Health Logs

Use Loki or Grafana Explore to inspect hardware health logs for a host:

```logql
{k8s_container_name="nico-hardware-health"} |= "<machine-id>"
```

Health report events include fields such as:

```text
collector=sensor_collector
report_source=bmc-sensors
machine_id=Some(<machine-id>)
alert_count=<n>
success_count=<n>
```

For leak-related events, look for:

```text
report_source=tray-leak-detection
```

Health report records exported over OTLP carry versioned routing fields, counts, and structured success entries by default. Refer to the [OTLP health-report log contract](../architecture/health_aggregation.md#otlp-health-report-log-contract) for the complete attribute schema.

Keep the following in mind when configuring health report records:

- The per-target `include_alert_details` setting defaults to `false`. This omits `health_report.alerts` and `health_report.alerts.dropped`. Set `include_alert_details` to `true` on a `[[sinks.otlp.targets]]` entry to add `health_report.alerts` when the report has alerts.

- *The setting is per-target*. This means that, for example, a debugging destination can receive detail, while a long-term store receives the routing, count, and success evidence without needing to store free-form alert messages.

- The JSON array in `health_report.alerts` contains the first 64 alerts in report order, each with `probe_id`, `message`, `classifications`, and `target` if the alert names one. Sensor alerts also carry `powersupply_id` and `physical_context` when the sensor reports them, so a consumer can attribute the alert to a power supply without parsing the sensor name.

- `health_report.alerts.dropped` appears only when details are enabled *and* the report has more than 64 alerts. It contains the number of omitted alerts beyond those first 64.

- Probe IDs use health API names: for example, OOB GPU inventory alerts appear as `SkuValidation` to deduplicate with the in-band SKU alerts.

### Redfish Resource Status OTLP Log Contract

When `[processors.resource_status]` and `[sinks.otlp]` are enabled, NICo projects status observations from its existing source collectors into OTLP logs. Entity discovery supplies System and Chassis observations, the manager collector supplies Manager observations, and the firmware collector supplies UpdateService/FirmwareInventory observations. There is no separate status polling task: each resource type follows its source collector's cadence and reuses the Redfish response that collector already fetched. A resource is included in its type report even when its `Status` property is absent so missing status is distinguishable from healthy status.

`[processors.resource_status]` is disabled by default. Enable it together with the source collectors whose status you need. The manager collector is enabled by default; firmware collection is
opt-in:

```toml
[collectors.firmware]
enabled = true
firmware_refresh_interval = "30m"

[processors.resource_status]
enabled = true
```

Firmware collection continues to emit its existing version inventory records for resources that provide a version. Versionless FirmwareInventory resources are still included in the firmware resource-status report.

NICo emits one resource-status record for each resource type observed in a source collector iteration. System and Chassis remain separate records even though entity discovery obtains both. Resource details are aggregated in the JSON log body, while low-cardinality attributes provide routing fields and the aggregate result.

Resource-status records use `event.type = "redfish.resource_status"` and carry these structured attributes:

| Attribute | OTLP type | Presence | Value |
|---|---|---|---|
| `redfish.resource_status.schema_version` | string | Always | `v2` for the contract documented here. |
| `redfish.resource.type` | string | Always | `system`, `manager`, `chassis`, or `firmware`. |
| `redfish.resource.count` | integer | Always | Number of resources observed in the source iteration, including any whose detail exceeds the body limit. |
| `redfish.resource_status.aggregate_health` | string | Always | `Critical`, `Warning`, `Unknown`, or `OK` for the complete report. |

The log body is a JSON object with `resources` and `resourcesDropped`. Each resource contains `id`, `name`, and `status`. Status contains the canonical Redfish `state`, `health`, `healthRollup`, and `conditions` fields. Each condition contains `timestamp`, `messageId`, `severity`, and `conditionType`; all except `messageId` can be `null`. A missing individual value is JSON `null`; if the resource omits the entire `Status` object, `status` is `null`. Redfish health values that nv-redfish does not recognize are discarded during decoding and are treated as missing.

The body is limited to 1 MiB, or less when the OTLP target's request-size limit requires space for the surrounding OTLP envelope. Resources whose base detail fits are selected before conditions, so an omitted resource cannot consume a condition slot. At most 64 conditions from included resources are retained, prioritizing `Critical` conditions, then `Warning`, then all other or missing severities; a condition that does not fit in the remaining byte budget is skipped. Included resources and retained conditions preserve their source order. `conditionsDropped` gives the number omitted for each resource, or `0` when `conditions` is `null`. A resource whose base detail cannot fit is omitted, and `resourcesDropped` gives the number omitted. Aggregate health and `redfish.resource.count` still cover every observed resource, including omitted detail.

Aggregate health uses the first matching result in this order:

1. `Critical` when any resource reports a `Critical` health, health rollup, or condition severity.
2. `Warning` when any resource reports a `Warning` health, health rollup, or condition severity.
3. `Unknown` when any resource has no available health signal, including after an unsupported value is discarded.
4. `OK` when every resource has an `OK` health signal.

Record severity follows the aggregate result: `ERROR` for `Critical`, `WARN` for `Warning`, and `INFO` for `Unknown` or `OK`. Missing status remains missing rather than being reported as `OK`.

Because the aggregate covers the complete current report, a platform with resources that never expose status can remain `Unknown` after a separate `Warning` resource recovers to `OK`.

When `[sinks.tracing]` is enabled, each report is also logged as "Redfish resource status report" with `resource_type`, `resource_count`, aggregate health across the complete report, and up to 16 resource summaries containing ID, health, and health rollup. `resource_summaries_dropped` counts additional summaries omitted from the tracing event.

## DPU Health Checks

`dpu-agent` runs on managed DPUs and reports DPU health to NICo. The BlueField
chart is named `nico-dpu-agent`. A systemd deployment uses
`forge-dpu-agent.service`. A DPF deployment runs the `nico-dpu-agent` container,
and centralized logs identify it as `nico-dpu-agent`.

The agent checks DPU service health, networking state, HBN/NVUE configuration,
DHCP behavior, BGP status, and heartbeat. DPU health is part of aggregate host
health, so an otherwise healthy host can still be unavailable when its DPU is
unhealthy.

See also:

- [DPU Lifecycle Management](../dpu-management/dpu-lifecycle-management.md)
- [DPU Configuration](../dpu-management/dpu_configuration.md)
- [Stuck in WaitingForNetworkConfig and DPU Health](../playbooks/stuck_objects/waiting_for_network_config.md)

### DPU Agent Configuration

Key `nico-dpu-agent` chart values:

| Config area | Value | Meaning |
|---|---|---|
| `certsDir` | site certificate directory | Host certificate directory mounted into the agent container. |
| `securityContext.capabilities.add` | `NET_ADMIN`, `SYS_ADMIN`, `DAC_OVERRIDE`, `NET_RAW` | Linux capabilities used for network and system operations. |
| `hbn.nvue_https_address` | `nvue` | NVUE service name used by the agent. |
| `hbn.nvue_credentials_secret_name` | site value | Secret containing NVUE credentials. |
| `hbn.nvue_password_key` | `password` | Secret key for the NVUE password. |
| `dhcp_server.interface_prepend` | empty by default | Optional DHCP interface prefix argument. |
| `dhcp_server.service_name` | set by DPF service integration | DHCP gRPC service name. |
| `fmds.service_name` | set by DPF service integration | FMDS gRPC service name. |
| `lldpSidecar.resources.requests` | `10m` CPU, `64Mi` memory | Default scheduler request for DPF LLDP collection. |
| `lldpSidecar.resources.limits` | `250m` CPU, `128Mi` memory | Default resource limit for DPF LLDP collection. |

The DaemonSet renders these core arguments:

```text
nico-dpu-agent run
  --hbn-config-mode=nvue-rest
  --agent-platform-type=containerized
  --dhcp-grpc-server=http://<dhcp-grpc-service>:10079
  --fmds-grpc-server=http://<fmds-grpc-service>:50052
```

If `dhcp_server.interface_prepend` is set, the chart also adds:

```text
--dhcp-server-interface-prepend=<prefix>
```

The pod sets these runtime environment variables:

| Environment variable | Source / value |
|---|---|
| `POD_IP` | Kubernetes pod IP field reference. |
| `NODE_NAME` | Kubernetes node name field reference. |
| `POD_NAME` | Kubernetes pod name field reference. |
| `POD_NAMESPACE` | Kubernetes namespace field reference. |
| `IGNORE_MGMT_VRF` | `1`. |
| `NVUE_HTTPS_ADDRESS` | DPF cluster NVUE endpoint. |
| `NVUE_USERNAME` | NVUE user configured for the deployment. |
| `NVUE_PASSWORD` | Secret key from `hbn.nvue_credentials_secret_name`. |
| `RUST_LOG` | `info`. |

### DPF LLDP Collection

A DPF-managed DPU pod includes a `nico-lldp-sidecar` container. It captures
LLDP-MED data through the DPU host's `lldpcli` and publishes `/data/lldp` for
the `nico-dpu-agent` container. A successful capture is refreshed every 120
seconds; a failure is retried after 30 seconds. The previous successful file is
retained across a collection failure, but the agent rejects it after five
minutes.

When physical uplink discovery is missing or stale, inspect both containers in
the DPU pod. Confirm that the sidecar can execute the host `lldpcli`, that
`/data/lldp` is being refreshed, and that the agent has not rejected the file as
too old. Centralized DPF logs identify the sidecar with
`systemd.unit=nico-lldp-sidecar`. A systemd-managed DPU does not use the
snapshot; its agent queries the local `lldpd` service directly.

The deployment and freshness contract is documented in [DPU LLDP Collection](../dpu-management/dpu_configuration.md#dpu-lldp-collection).

### Common DPU Alerts

Common DPU alert IDs include:

- `ContainerExists`
- `ServiceRunning`
- `DhcpServer`
- `Fmds`
- `BgpStats`
- `BgpPeeringTor`
- `BgpPeeringRouteServer`
- `Ifreload`
- `BgpDaemonEnabled`
- `PostConfigCheckWait`
- `DpuDiskUtilizationCritical`
- `HeartbeatTimeout`

`HeartbeatTimeout` means NICo has not received a recent health report
from the DPU agent. Check whether the DPU is powered, the agent is running, DPU
time is correct, and the DPU can reach NICo.

For `BgpPeeringTor`, start with the alert target and message. A p0 transport
failure includes `PreventAllocations` and blocks normal PXE readiness. A lone
p1 transport failure does not prevent allocation or block host state
transitions. An FRR message that states the session did not negotiate IPv6
unicast is an address family warning, not evidence that the transport session
is down.

`PostConfigCheckWait` is expected in one report after the agent changes HBN or
reloads local DHCP in ContainerExec mode. It includes `PreventAllocations` and
`PreventHostStateChanges`, then clears when the agent sends a fresh sample. If
it appears in consecutive reports, check the DPU agent logs for repeated
configuration applications.

On DPF, `DhcpServer` and `Fmds` mean that the DPU agent could not reach or update the DHCP server or FMDS pod on that DPU, and the message contains the error. Both prevent allocations but not host state changes. Check whether that pod is running on the DPU.

While its push to FMDS fails, the agent does not acknowledge an instance configuration that FMDS has not accepted from it. Until FMDS accepts the current instance configuration, the `nico-admin-cli instance show <instance-id>` output shows `CONFIGS SYNCED` as `Pending`. An instance that would otherwise be `Ready` shows `TENANT STATE` as `Configuring`. An instance still provisioning remains `Provisioning`.

This happens when the instance configuration changes while pushes fail, and when FMDS has accepted nothing for the instance from the running agent, for example when the agent starts before its FMDS pod is reachable. An instance that the agent cannot parse is an exception: the agent can then report no version, which NICo reads as synchronized.

While the instance is `Configuring`, NICo REST rejects a request to enter [online repair](../manuals/repair/online_repair.md) with HTTP 400 and keeps Ethernet interfaces that an instance update removed in `Deleting` status.

A `Ready` instance does not prove that FMDS holds its metadata. The agent tracks what FMDS accepted from it, not what FMDS serves. If the FMDS pod restarts, it loses the metadata, and while later pushes fail the agent keeps acknowledging the version accepted before the restart. Use the `Fmds` alert, not the instance state, to detect the failure. Refer to [`Fmds`](../architecture/health/health_probe_ids.md#fmds) for each case.

Refer to [DPU ToR Uplink Health](../dpu-management/dpu_configuration.md#dpu-tor-uplink-health)
for the configuration values, classifications, and complete transport matrix.

### DPU Logs

Use Loki to inspect DPU agent logs. Select the query for the deployment path:

```logql
{systemd_unit="forge-dpu-agent.service", machine_id="<machine-id>"}
{systemd_unit="nico-dpu-agent", machine_id="<machine-id>"}
```

Use the hostname label when the DPU has not learned its machine ID:

```logql
{systemd_unit="forge-dpu-agent.service", host_name="<host-name>"}
{systemd_unit="nico-dpu-agent", host_name="<host-name>"}
```

On a systemd DPU, use `journalctl` for direct service logs:

```bash
journalctl -u forge-dpu-agent.service -e --no-pager
```

Restart the systemd agent when required:

```bash
systemctl restart forge-dpu-agent.service
```

## Health Alert Lifecycle

NICo health alerts are source-based. A health source submits a fresh report, and
NICo uses the latest report from each source to calculate aggregate health.

A typical alert flow:

1. A source reports an alert such as `PoweredOff` with target `<bmc-ip>`.
2. NICo adds the alert to aggregate host health.
3. Classifications such as `PreventAllocations` define the operational effect.
4. The health view shows the alert ID, target, message, start time, and
   classifications.
5. Metrics and logs identify the responsible source.
6. After remediation, the source submits a fresh report that marks the check
   successful or omits the previous alert.
7. NICo merges the fresh report and aggregate host health returns to healthy.

If a health override created the alert, remove or replace the override after the
operational reason ends.

## Inspect Current Health

Start with the host health page in the Admin Web UI:

```text
https://<nico-api-hostname>/admin/machine/<machine-id>/health
```

Inspect the aggregate health table first. For each alert, note:

- `ID`
- `Target`
- `In Alert Since`
- `Message`
- `Tenant Message`
- `Classifications`

Then inspect component health to identify the source: hardware health, DPU
health, validation, discovery, rack health, or health override.

Use the health history table to review recent transitions. This helps identify
whether an alert is new, recurring, or already cleared by a later health report.

Admin CLI examples:

```bash
nico-admin-cli machine show <machine-id>
nico-admin-cli machine health-override show <machine-id>
```

## Health Overrides

Health overrides add manual or service-created health reports into the same
aggregate health model as automated checks. Overrides are shared health
mechanisms; they are not specific to hardware health.

Use overrides for controlled states such as maintenance, validation, repair,
break-fix, or temporary automation control. Do not use an override as a
substitute for resolving the underlying condition.

### Merge and Replace

| Override mode | Use |
|---|---|
| Merge | Adds a specific health condition while preserving automated health sources. Use this for most manual workflows. |
| Replace | Replaces aggregate health for the target. Use only as a tightly controlled exception because it can hide automated health sources. |

DPU replace overrides are rejected by the API.

### Override Templates

The `nico-admin-cli machine health-override add` command supports templates
for common workflows:

| Template | Use |
|---|---|
| `HostUpdate` | Mark host as in DPU reprovision or host update. |
| `InternalMaintenance` | Internal maintenance window. |
| `OutForRepair` | Host removed from service for repair. |
| `ComputeTrayDueForSwap` | Compute tray about to be moved or replaced. Also removes the host's GPUs from every NVLink partition, and the NVLink partition monitor reports progress under the `nvlink-isolation` source (`NvlinkIsolationPending` or `NvlinkIsolated`); see [Moving or Replacing a Compute Tray](../manuals/nvlink_partitioning.md#moving-or-replacing-a-compute-tray). |
| `Degraded` | Mark host as degraded. |
| `Validation` | Mark host for validation. |
| `SuppressExternalAlerting` | Suppress external alerting behavior. |
| `MarkHealthy` | Force healthy. |
| `StopRebootForAutomaticRecoveryFromStateMachine` | Block automatic recovery reboots during manual work. |
| `TenantReportedIssue` | Tenant-reported issue while releasing an instance. |
| `RequestOnlineRepair` | Keep an unhealthy instance assigned until the online repair override is cleared. |
| `RequestRepair` | Tenant-reported issue requiring repair. |

Examples:

```bash
nico-admin-cli machine health-override show <machine-id>

nico-admin-cli machine health-override add <machine-id> \
  --template RequestRepair \
  --message "Manual repair trigger for tenant-reported issue"

nico-admin-cli machine health-override add <machine-id> \
  --template OutForRepair \
  --message "Automated repair failed, requires manual investigation"

nico-admin-cli machine health-override remove <machine-id> repair-request
nico-admin-cli machine health-override remove <machine-id> tenant-reported-issue
```

Before creating an override, identify the current aggregate health, choose the
smallest effect that matches the workflow, include a clear message, and define
the removal condition. After remediation, remove or replace the override and
verify aggregate health.

## Prometheus Metrics

NICo charts expose Prometheus scraping through `ServiceMonitor` resources.
ServiceMonitors are disabled by default in chart values and enabled in the full
example for selected services.

Example:

```yaml
nico-api:
  serviceMonitor:
    enabled: true
    interval: 30s
    scrapeTimeout: 25s

nico-hardware-health:
  serviceMonitor:
    enabled: true
    interval: 30s
    scrapeTimeout: 25s
```

ServiceMonitors from the charts:

| Component | ServiceMonitor | Metrics port |
|---|---|---:|
| `nico-api` | `nico-api-metrics` | `1080` |
| `nico-dsx-exchange-consumer` | `nico-dsx-exchange-consumer-metrics` | `9009` |
| `nico-hardware-health` | `nico-hardware-health-metrics` | `9009` |
| `nico-bmc-proxy` | `nico-bmc-proxy-metrics` | `1080` |
| `nico-dhcp` | `nico-dhcp-metrics` | `1089` |
| `nico-pxe` | `nico-pxe-metrics` | `8080` |
| `nico-ssh-console-rs` | `nico-ssh-console-rs-metrics` | `9009` |
| `unbound` | `unbound-metrics` | `9167` |

Check rendered ServiceMonitors:

```bash
kubectl get servicemonitor -n nico-system
kubectl get servicemonitor -n nico-system nico-api-metrics
kubectl get servicemonitor -n nico-system nico-hardware-health-metrics
kubectl get servicemonitor -n nico-system nico-dsx-exchange-consumer-metrics
```

Core health metrics currently use `carbide_*` metric names. Some dashboards and
site configurations also expose host-health rollups with the `forge_*` prefix.
Use the literal metric name that exists in the target site.

Useful core metric families:

| Metric | Use |
|---|---|
| `carbide_hosts_health_status_count` | Host health counts split by `healthy` and `in_use`. |
| `carbide_hosts_health_overrides_count` | Active merge and replace health overrides. |
| `carbide_hosts_unhealthy_by_probe_id_count` | Active unhealthy hosts by probe ID and probe target. |
| `carbide_hosts_unhealthy_by_classification_count` | Active unhealthy hosts by health-alert classification. |
| `carbide_machines_per_state` | Fleet distribution by machine state. |
| `carbide_machines_per_state_above_sla` | Machines above state-machine SLA. |

Use the Host Health dashboard panels for fleet-level rollups, including host
health status, health overrides, probe alerts, and alert classifications.
Example dashboard queries:

```promql
sum by (healthy, in_use) (
  max by(healthy, in_use) (
    forge_hosts_health_status_count{fresh="true"}
  )
)
```

```promql
sum by(override_type) (
  max by(override_type, in_use) (
    forge_hosts_health_overrides_count{fresh="true"}
  )
)
```

```promql
sum by(probe_id) (
  max by(probe_id, probe_target) (
    forge_hosts_unhealthy_by_probe_id_count{fresh="true"}
  )
)
```

```promql
sum by(classification) (
  max by(classification, in_use) (
    forge_hosts_unhealthy_by_classification_count{fresh="true"}
  )
)
```

### Per-Object Health Metrics

The aggregate metrics above report *counts* of unhealthy objects. To identify
*which* objects carry a given health-alert classification, NICo can emit one
additional time series per affected object:

```text
carbide_object_unhealthy_by_classification_count{object_type="machine",object_id="fm100...",classification="Hardware",in_use="true"} 1
```

Labels:

| Label | Values |
|---|---|
| `object_type` | `machine`, `switch`, `rack`, `power_shelf` |
| `object_id` | The object's NICo id. |
| `classification` | The health-alert classification. |
| `in_use` | Machines only: whether a tenant instance uses the host. |

Emission is opt-in per classification to contain cardinality: series count
still scales with fleet size (one series per matching object per listed
classification — an object carrying two enabled classifications emits two
series), but only for the classifications you list. It is disabled by
default; enable it in the NICo API config by listing the classifications to
emit:

```toml
[observability]
per_object_metrics_for_classifications = ["Hardware", "PreventAllocations"]
```

With an empty list (the default) the metric is not registered at all; the
aggregate health metrics are unaffected either way. Series disappear
automatically when the object becomes healthy, loses the classification, or
is deleted — entries are retained for the registry's hold period, which is
configured slightly longer than the state controllers' `metric_hold_time`.

For example, use the following PromQL query to list hosts blocked from allocations by a hardware problem, or alert when hardware-unhealthy machines accumulate fleet-wide:

```promql
carbide_object_unhealthy_by_classification_count{object_type="machine",classification="Hardware",in_use="false"}

count(carbide_object_unhealthy_by_classification_count{object_type="machine",classification="Hardware"}) > 10
```

### Per-object state progress metrics

NICo can expose current state progress for individual machines, switches,
power shelves, and racks (plus network segments, VPC prefixes, SPDM
attestation, IB partitions, NVLink domains, and extension services) from a
dedicated Prometheus listener. This endpoint is disabled by default and uses a
separate registry, so enabling it
does not add high-cardinality series to the existing `/metrics` endpoint.

```toml
[observability.per_object_state_metrics]
enabled = true
listen_address = "[::]:9091"
# Defaults to all supported object types; also valid: "network_segment",
# "vpc_prefix", "spdm_attestation", "ib_partition", "nvlink_domain",
# "extension_service".
object_types = ["machine", "switch", "power_shelf", "rack"]
```

Scrape `/metrics` on the configured address at a relatively slow interval
(60–120 seconds is normally sufficient). Queries joining these metrics with
aggregate or health metrics require both the main and per-object endpoints to
be scraped into the same Prometheus.

When deploying with the Helm chart, set
`nico-api.service.perObjectStateMetrics.enabled=true`; this configures the
application listener, container port, and Service together. Enable its
ServiceMonitor with `nico-api.perObjectStateMetricsServiceMonitor.enabled=true`.
If `configFiles.nicoApiConfig` replaces the chart's bundled application
configuration, that custom TOML must include the section above explicitly.

| Metric | Meaning |
|---|---|
| `carbide_object_state_entered_timestamp_seconds` | One series per live object, labeled with its normalized current `state` and `substate`. Subtract it from `time()` to calculate state age. |
| `carbide_object_state_sla_seconds` | The resolved SLA for the current state. States without an SLA emit no series. |
| `carbide_object_manual_intervention_required` | Value `1` while the latest handler result or a terminal failed/error state requires operator action; `reason` is a bounded token (`error` for object types whose stored cause is free text). |
| `carbide_object_info` | Stable traits used for joins: rack, SKU, vendor, and model where known. |
| `carbide_machine_dpu_info` | One series for each host-to-DPU association. |
| `carbide_machine_instance_info` | The current machine-to-instance and tenant association. |

For example, this query finds objects that have exceeded their own resolved
SLA:

```promql
(time() - carbide_object_state_entered_timestamp_seconds)
  > on(object_type, object_id, state, substate) group_left()
    carbide_object_state_sla_seconds
```

DPU metrics:

| Metric | Use |
|---|---|
| `carbide_dpus_up_count` | DPUs with network status observations within the configured DPU up threshold. |
| `carbide_dpus_healthy_count` | DPUs whose latest health report is healthy. |
| `carbide_dpu_health_check_failed_count` | Failed DPU health checks by probe. |
| `carbide_dpu_agent_version_count` | DPU-agent version distribution. |
| `carbide_dpu_firmware_version_count` | DPU firmware version distribution. |
| `forge_dpu_agent_network_reachable` | DPU-to-DPU reachability. |
| `forge_dpu_agent_network_latency` | DPU-to-DPU latency. |
| `forge_dpu_agent_network_loss_percentage` | Packet loss in a DPU network check cycle. |
| `forge_dpu_agent_network_monitor_error` | Network monitor errors unrelated to connectivity. |
| `forge_dpu_agent_network_communication_error` | Communication errors to a destination DPU. |

## API Health and Availability

The NICo API is required for health inspection, health report ingestion,
administrative workflows, and state-machine visibility. Check API health before
debugging a host-specific health issue.

Check Kubernetes status:

```bash
kubectl get deploy -n nico-system nico-api
kubectl get pods -n nico-system -l app.kubernetes.io/name=nico-api
kubectl get svc -n nico-system nico-api
```

Check API metrics scraping:

```bash
kubectl get servicemonitor -n nico-system nico-api-metrics
```

Use Loki or Grafana Explore to inspect API logs:

```logql
{k8s_container_name="nico-api"} |= "<machine-id>"
```

```logql
{k8s_container_name="nico-api"} |= "<bmc-ip>" != "SPAN"
```

## Grafana, Loki, and Logs

Use Grafana dashboards for fleet-level triage and Loki for source-specific logs.
Start from aggregate host health, identify the alert source and `inAlertSince`,
then query logs around that time.

Common Loki patterns:

```logql
{systemd_unit="forge-dpu-agent.service", machine_id="<machine-id>"}
{systemd_unit="nico-dpu-agent", machine_id="<machine-id>"}
```

```logql
{k8s_container_name="nico-hardware-health"} |= "<machine-id>"
```

Some sites expose machine identity as a log label. When that label is present,
prefer a label filter over a free-text match:

```logql
{machine_id="<machine-id>"}
```

Console logs are shipped by the `nico-ssh-console-rs` OpenTelemetry Collector
sidecar when enabled:

```yaml
nico-ssh-console-rs:
  lokiLogCollector:
    enabled: true
    image:
      repository: ghcr.io/open-telemetry/opentelemetry-collector-releases/opentelemetry-collector-contrib
      tag: "0.81.0"
```

The sidecar tails:

```text
/var/log/consoles/{machineid}_{bmc_ip}.log
```

It labels console logs with `machineid` and an SSH console exporter label:

```logql
{machineid="<machine-id>", exporter="nico-ssh-console-rs"}
```

Labels vary by log source. Use the Loki label browser to choose the most
specific label available. Common labels include:

- `k8s_container_name`
- `k8s_namespace_name`
- `k8s_pod_name`
- `machine_id`
- `machineid`
- `host_machine_id`
- `host_name`
- `systemd_unit`
- `exporter`
- `level`

`logcli` can be used for repeatable terminal-based Loki queries when direct Loki
access is configured for the site. Use the same LogQL selectors shown above.
For example:

```bash
logcli query --since=1h '{k8s_container_name="nico-hardware-health"} |= "<machine-id>"'
logcli query --since=1h '{systemd_unit="forge-dpu-agent.service"} |= "<machine-id>"'
logcli query --since=1h '{systemd_unit="nico-dpu-agent"} |= "<machine-id>"'
```

### Dashboard Starting Points

Use the site-level health dashboard for fleet triage before drilling into logs.
Start with these panels when they are available:

| Dashboard area | Use |
|---|---|
| Host Health | Site-level host health, probe alerts, classifications, and overrides. |
| DPU Status | DPU health, heartbeat, version, and firmware distribution. |
| Hardware Health Monitor Service Metrics | Hardware-health scrape and collector behavior. |
| Site Explorer | Endpoint discovery and exploration behavior. |
| Machine Update Manager | Update workflow health and state-machine interaction. |

For host-health triage, the highest-value panels are Healthy Host Percentage,
Health Status, Health Overrides, Health Probe Alerts, and Health Alert
Classifications.

## Troubleshooting

| Symptom | Check | Next action |
|---|---|---|
| Host is unhealthy with `PoweredOff` | Admin Web UI health page and hardware-health logs around `inAlertSince`. | Confirm BMC power state and whether the alert target is the expected BMC IP. |
| Host is unhealthy with `HeartbeatTimeout` for the DPU agent | For systemd, use `journalctl -u forge-dpu-agent.service -e --no-pager`. For DPF, query the `nico-dpu-agent` logs in Loki. | Confirm the DPU is powered, its time is synchronized, and it can reach NICo. Restart the systemd service or DPF pod only when service remediation requires it. |
| Host has active overrides | `nico-admin-cli machine health-override show <machine-id>` and the Health Overrides dashboard panel. | Verify the override reason is still valid. Remove temporary overrides after the condition ends. |
| Health metrics are missing | `kubectl get servicemonitor -n nico-system` and the component-specific ServiceMonitor. | Enable the chart `serviceMonitor` block or fix the Prometheus selector/namespace match. |
| Hardware-health logs do not show reports for a host | Loki query for `k8s_container_name="nico-hardware-health"` and the machine ID. | Confirm hardware-health is running, BMC discovery found the endpoint, and the collector is enabled for the source. |
| DPU health probes fail for BGP, DHCP, or ifreload | DPU-agent logs and DPU Status dashboard panels. | Use the DPU health alert ID to choose the subsystem-specific runbook or service check. |
| API health inspection or admin pages are unavailable | `kubectl get deploy`, `pods`, and `svc` for `nico-api`; query API logs. | Restore API availability before debugging host-specific health state. |

## Triage Workflow

1. Open aggregate host health.
2. Record the alert ID, target, message, `inAlertSince`, and classifications.
3. Identify the source: hardware health, DPU health, validation, discovery, rack
   health, or override.
4. Use the source-specific metrics and logs for that alert.
5. Remediate the underlying condition.
6. Wait for a fresh health report from the responsible source.
7. Confirm aggregate host health returns to healthy.
8. Remove temporary overrides used during the investigation.
