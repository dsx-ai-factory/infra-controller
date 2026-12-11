# Hardware Health Service

The `carbide-health` package builds the `forge-hw-health` binary. The deployed
component is named `nico-hardware-health`.

The quickest local test runs the service against the repository's HTTPS
Redfish simulator. The supplied configuration uses one static BMC endpoint,
enables tracing and Prometheus output, and disables NICo API discovery and all
health-report sinks. No NICo API server, database, or Kubernetes cluster is
needed for this workflow.

## Static endpoint credentials

Static endpoints require one shared JSON credentials file for both
static endpoint lists. Inline `username` and `password` fields are rejected:

```toml
[endpoint_sources]
static_credentials_file = "/run/secrets/bmc/credentials.json"

[[endpoint_sources.static_bmc_endpoints]]
ip = "192.0.2.1"
mac = "aa:bb:cc:dd:ee:ff"
credentials_profile = "bmc"

[[endpoint_sources.static_switch_host_endpoints]]
ip = "192.0.2.2"
mac = "aa:bb:cc:dd:ee:01"
credentials_profile = "switch"
switch = { serial = "switch-01" }
```

See [credentials.example.json](example/credentials.example.json) for the schema.
The optional `profiles` map contains named credential sets; `overrides` contains
partial credentials keyed by MAC, ignoring letter case. Omitted and empty maps
both contain no entries. `credentials_profile` selects a profile explicitly,
requires a configured file, and rejects unknown names; there is no default.

Fields resolve independently: **per-MAC override → selected profile**. Omitted
or `null` fields inherit; empty strings are explicit values.
Usernames are required; passwords are optional. Target MACs must be unique
across both static lists.

The file path is required when either static list is nonempty and has no
default; relative paths use the working directory. One reader is shared across
targets. Startup rejects missing or
malformed files, unknown profiles, and missing usernames, logging the file path
and, for lookup errors, the target MAC.

File events trigger reloads; 60-second polling also detects atomic replacements
and Kubernetes Secret updates. Replace complete files atomically. Missing files,
unknown fields, invalid types or MACs, and malformed JSON retain the
entire last valid snapshot. Parse errors report line/column when available and
redact values.

Consumers refresh from the cached snapshot after authentication fails. Redfish
reads retry; mutating calls are not replayed. NVUE REST fetches again on the next
collection pass. gNMI refreshes before reconnecting; established streams remain
connected. Rotation can cause rejected requests or a failed REST collection pass.

Profile/override changes need no restart. Removed overrides restore profile values;
removing a selected profile or the last username causes lookup errors. Main
configuration changes, including targets and profile selections, require restart.

## TCP reachability metrics

Enable `[collectors.reachability]` in the configuration to probe the direct TCP
ports used by eligible enabled collectors. Reachability collection is disabled
by default. The default interval is 30 seconds and the per-attempt timeout is
3 seconds; see [the example configuration](example/config.example.toml).

Each probe emits `tcp_port_reachable_state` (`1` for success, `0` for failure).
Successful probes also emit the `tcp_port_connect_duration_seconds` gauge using
the elapsed time of that same connection attempt, without extra connections or
retries. Both metrics use the configured sink prefix and carry `service`,
`target_ip`, and `port` labels along with the endpoint labels.

Duration values retain fractional seconds: a 250-microsecond connection is
reported as `0.00025`, matching the existing `reachability.probe_duration_seconds`
log attribute and Prometheus base-unit conventions.

Failed probes emit no duration sample and remove any retained Prometheus duration
for that target. A zero duration is not used to represent failure. Metric sinks
receive observations independently of the configured log policy.

Connect duration excludes TLS, authentication, and application processing. Probes
bypass configured BMC proxies; transparent network interception can still make
the measurement reflect the interceptor rather than the target. These metrics
do not generate health reports.

## Prerequisites

- Run every command from the repository root.
- Install `cargo` and the Rust toolchain pinned by
  [`rust-toolchain.toml`](../../rust-toolchain.toml).
- Make sure TCP ports `1266` and `9009` are free.

The first `cargo run` builds its binary and dependencies, so it can take
several minutes.

## Run against `bmc-mock`

Start the mock BMC in one terminal:

```bash
cargo run -p bmc-mock
```

Wait for the mock BMC to report that it is listening on port `1266`.

In a second terminal, start hardware health with the local-test
configuration:

```bash
cargo run -p carbide-health --bin forge-hw-health -- \
  crates/health/example/config.bmc-mock.toml
```

The argument after `--` is the configuration-file path. Always pass this path
for the standalone test: running without it uses defaults that enable NICo API
discovery and health-report sinks.

To include debug logs from the hardware-health crate, set `RUST_LOG` when
starting it:

```bash
RUST_LOG=carbide_health=debug \
  cargo run -p carbide-health --bin forge-hw-health -- \
  crates/health/example/config.bmc-mock.toml
```

## Verify collection

Use a third terminal to query the listener on port 9009:

```bash
curl --fail --silent --show-error http://127.0.0.1:9009/livez
curl --fail --silent --show-error http://127.0.0.1:9009/metrics \
  | rg '^carbide_'
curl --fail --silent --show-error http://127.0.0.1:9009/telemetry \
  | rg '^carbide_hardware_health_'
```

The expected results are:

- `/livez` returns `ok`. This proves that the HTTP listener is running; it
  does not prove that a BMC collection succeeded.
- `/metrics` contains service-level discovery, collector, and process metrics.
- `/telemetry` contains per-sensor gauges after the first discovery and sensor
  collection pass. The default sensor poll interval is 60 seconds.

Set `component_health_state = true` under `[sinks.prometheus]` and restart
Hardware Health to export these gauges on `/metrics`. The setting defaults to
`false` and requires an enabled Prometheus sink.

- `carbide_hardware_health_component_health_state` reports severity as `1`
  healthy, `2` warning, `3` degraded, or `4` critical.
- `carbide_hardware_health_component_health_observed_time_seconds` reports
  the selected report's observation time in Unix seconds.

Both gauges have `rack_id`, `component_type`, `component_uid`, and `report_source`
labels. The component UID uses a valid NICo ID or falls back to a hardware
serial. A static switch needs a valid `switch.id` or a hardware serial in
`switch.serial` to export either gauge. Legacy serial labels derived from an
endpoint MAC or a malformed switch ID are ineligible as component UIDs.

Reports need a rack ID, stable component identity, and observation time. The
gauges disappear when the last collector owning that component and source stops.
Prometheus recording rules can use the timestamp to decide when a report is
stale.

The tracing sink is also enabled, so the hardware-health terminal shows
endpoint discovery, collector events, and any collection errors.

## gNMI event metrics

The Prometheus sink excludes individual gNMI event records from `/telemetry`
because event IDs and creation times create distinct series for each occurrence.
The exclusion covers the built-in
`carbide_hardware_health_nvue_gnmi_events_on_change_row_severity` family and custom
metric mappings under `/system-events/system-event`, regardless of subscription
mode, metric name, unit, or metric prefix. Cached republication applies the same
exclusion. Aggregate counts and hardware state metrics remain eligible.

When `collectors.nvue.gnmi.system_events_enabled` is enabled (the default), the
built-in collector exposes `carbide_hardware_health_nvue_gnmi_events_total` on
`/metrics` for aggregate row counts by severity and logs individual event details.
Custom subscriptions alone do not produce the built-in counter or detailed event
logs. A configured OTLP sink receives built-in event metrics and custom metric
projections. OTLP export, collector caching, and reconciliation behavior are
unchanged.

## Inject an unhealthy sensor

`bmc-mock` supports runtime response injection. The following rule changes the
first temperature sensor in the default mock profile to a critical reading:

```bash
curl --fail --insecure --silent --show-error \
  --request POST \
  --header 'content-type: application/json' \
  --data '{
    "id": "hot-temperature",
    "selector": {
      "OdataId": "/redfish/v1/Chassis/Chassis_0/Sensors/Temperature_1"
    },
    "action": {
      "JsonMerge": {
        "Reading": 100,
        "Status": {"Health": "Critical"}
      }
    }
  }' \
  https://127.0.0.1:1266/injection/rules
```

After the next sensor poll, inspect the affected telemetry and the
hardware-health logs:

```bash
curl --fail --silent --show-error http://127.0.0.1:9009/telemetry \
  | rg 'sensor_name="Temperature 1"'
```

Remove all injection rules to restore normal mock readings:

```bash
curl --fail --insecure --silent --show-error \
  --request DELETE \
  https://127.0.0.1:1266/injection/rules
```

For a faster fault-injection loop, copy
[`config.bmc-mock.toml`](example/config.bmc-mock.toml), add this section, and
run hardware health with the copied file:

```toml
bmc_request_concurrency = 4

[collectors.sensors]
sensor_fetch_interval = "5s"
include_sensor_thresholds = true
```

## Stop the test

Press Ctrl-C in the hardware-health terminal and then in the `bmc-mock`
terminal. Mock injection rules are held in memory and are discarded when
`bmc-mock` exits.

For the complete configuration surface, including real BMC endpoints,
additional collectors, OTLP, and NICo API sinks, see
[`config.example.toml`](example/config.example.toml).
