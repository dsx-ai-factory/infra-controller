/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use arc_swap::ArcSwap;
use carbide_hw_identification::host_bluefield::HostBlueFieldRules;
use carbide_hw_identification::host_serial::HostSerialRules;
use carbide_utils::HostPortPair;
use carbide_utils::config::{
    as_duration, as_std_duration, deserialize_arc_atomic_bool, serialize_arc_atomic_bool,
};
use chrono::Duration;
use duration_str::{deserialize_duration, deserialize_duration_chrono};
use model::expected_machine::HostDpuPolicy;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// SiteExplorer related configuration for hardware discovery and ingestion.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SiteExplorerConfig {
    /// Whether SiteExplorer is enabled. Dynamically toggleable at runtime via SetDynamicConfig.
    #[serde(
        default = "SiteExplorerConfig::default_enabled",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub enabled: Arc<AtomicBool>,
    /// Skip BMCs without an explored endpoint when planning periodic exploration.
    /// Existing endpoints still refresh and proceed through preingestion. Defaults
    /// to false. Read at startup; changing it requires a restart.
    #[serde(default)]
    pub disable_endpoint_creation: bool,
    /// Disable SiteExplorer's automatic BMC resets, host power changes, Lenovo
    /// setup, and DPU mode changes for every BMC. Exploration and independent
    /// preingestion/controller workflows continue. Defaults to false.
    /// Read at startup; changing it requires a restart.
    #[serde(default)]
    pub disable_remediation: bool,
    /// How long a retained boot interface pair stays applicable (`None` =
    /// forever). Deliberately not part of the `[site_explorer]` section
    /// (serde skips it): setup copies the top-level
    /// `retained_boot_interface_window` here so site-explorer's ingest paths
    /// honor the same knob as DHCP.
    #[serde(skip)]
    pub retained_boot_interface_window: Option<chrono::Duration>,
    /// Whether proactive host discovery can use IPv6-only admin segments. Setup copies
    /// `[fnn.admin_vpc].enabled`; this is not an independent `[site_explorer]` setting.
    #[serde(skip)]
    pub admin_fnn_enabled: bool,
    /// The interval at which site explorer runs.
    #[serde(
        default = "SiteExplorerConfig::default_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval: std::time::Duration,
    /// The maximum amount of nodes that are explored concurrently. `0` is
    /// treated as `1`.
    #[serde(default = "SiteExplorerConfig::default_concurrent_explorations")]
    pub concurrent_explorations: u64,
    /// How many routine (non-requested) endpoints should be explored in a single run.
    /// This bounds only the background refresh work: previously unseen endpoints
    /// and stale endpoints whose reports we want to update. Endpoints with the
    /// `exploration_requested` flag set are always attempted, regardless of this
    /// value, because operators rely on that flag for guaranteed next-tick attempts.
    /// Within the budget, three tiers share the slots: 70 percent for unexplored
    /// endpoints (oldest interface first), 20 percent for endpoints waiting on
    /// their next report, those at an expected machine, switch or power shelf
    /// BMC MAC never explored successfully and those preingestion parked with
    /// `waiting_for_explorer_refresh` in a state that reads the next report
    /// (oldest report first), and 10 percent for the routine refresh of the
    /// oldest reports, among them every undeclared endpoint that never answered.
    /// Slots a tier cannot fill go to the other tiers in that order, so no slot
    /// is left unused while any tier has candidates.
    /// Below a budget of ten the smaller shares round to zero.
    /// Parallelism for every kind of exploration is still bounded by
    /// `concurrent_explorations`.
    /// If the value is set too high the site exploration will take a lot of time
    /// and the exploration report will be updated less frequent. Therefore it
    /// is recommended to reduce `run_interval` instead of increasing
    /// `explorations_per_run`.
    #[serde(default = "SiteExplorerConfig::default_explorations_per_run")]
    pub explorations_per_run: u64,

    /// How many explorations of a BMC in a row must time out before its
    /// `BmcExplorationFailure` alert prevents allocations. Other exploration
    /// errors prevent allocations immediately. `1` blocks on the first timeout.
    /// Until then the BMC is re-explored ahead of the routine refresh.
    #[serde(
        default = "SiteExplorerConfig::default_exploration_timeouts_before_prevent_allocations"
    )]
    pub exploration_timeouts_before_prevent_allocations: u32,

    /// When false, SiteExplorer skips creating ManagedHost state machines; the
    /// DPU agent (scout) must self-register via the DiscoverMachine gRPC endpoint
    /// with create_machine=true. BMC preingestion is independent of this setting.
    #[serde(
        default = "SiteExplorerConfig::default_create_machines",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub create_machines: Arc<AtomicBool>,

    /// How many ManagedHosts should be created in a single run.
    #[serde(default = "SiteExplorerConfig::default_machines_created_per_run")]
    pub machines_created_per_run: u64,

    /// How many ManagedHosts `create_machines` creates at the same time within
    /// one run. Each in-flight creation holds one admin-lock admission permit
    /// (`admin_lock_admission_permits`, default 16) and one pool connection,
    /// so the effective value is clamped to one below the permit count. A
    /// permit count of 1 still allows one creation, which then holds the only
    /// permit while it runs. `1` creates hosts one after another and `0` is
    /// treated as `1`.
    #[serde(default = "SiteExplorerConfig::default_machine_creation_concurrency")]
    pub machine_creation_concurrency: u64,

    /// The minimum time between the extra identify-and-create passes for the
    /// switches and power shelves whose endpoints have completed preingestion
    /// while `create_machines` still has hosts to create in a run. A pass
    /// starts once this interval has elapsed since the run started or since
    /// the previous pass and the host creations already in flight have
    /// finished. The pass also runs once at the end of every run, and
    /// `switches_created_per_run` and `power_shelves_created_per_run` count
    /// across all passes of a run. `0s` disables the extra passes. Read at
    /// startup. A change needs a restart.
    #[serde(
        default = "SiteExplorerConfig::default_switch_and_power_shelf_pass_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub switch_and_power_shelf_pass_interval: std::time::Duration,

    /// The longest one ManagedHost creation attempt may take once it holds
    /// its admin-lock admission permit. The deadline covers acquiring a pool
    /// connection, the creation transaction, and the after-commit admin
    /// address repair together. A transaction that exceeds it fails the
    /// attempt, releases the permit, and closes the connection instead of
    /// returning it to the pool; a later run retries the host. A repair that
    /// exceeds it leaves the host created and counts as a failed admin
    /// address reconciliation. The host reconciler's admin address repair
    /// has the same deadline, counted from its own admission permit. Keep it
    /// above the PostgreSQL `statement_timeout`, so the server ends a
    /// statement before the attempt is abandoned. Must be at least `1s` and
    /// at most `24h`. Configuration loading rejects other values. Read
    /// at startup. A change needs a restart.
    #[serde(
        default = "SiteExplorerConfig::default_machine_creation_timeout",
        deserialize_with = "SiteExplorerConfig::deserialize_machine_creation_timeout",
        serialize_with = "as_std_duration"
    )]
    pub machine_creation_timeout: std::time::Duration,

    /// Deprecated and ignored. NVOS credentials are rotated during switch
    /// pre-ingestion and by the switch controller after ingestion.
    #[serde(
        default = "SiteExplorerConfig::default_rotate_switch_nvos_credentials",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub rotate_switch_nvos_credentials: Arc<AtomicBool>,

    /// DEPRECATED: Use `bmc_proxy` instead.
    /// The IP address to connect to instead of the BMC that made the dhcp request.
    /// This is a debug override and should not be used in production.
    pub override_target_ip: Option<String>,

    /// DEPRECATED: Use `bmc_proxy` instead.
    /// The port to connect to for redfish requests.
    /// This is a debug override and should not be used in production.
    pub override_target_port: Option<u16>,

    /// The host:port to use as a proxy when making BMC calls to all hosts in NICo. This is used
    /// for integration testing, and for local development with machine-a-tron/bmc-mock. Should not
    /// be used in production.
    #[serde(
        default,
        deserialize_with = "deserialize_bmc_proxy",
        serialize_with = "serialize_bmc_proxy"
    )]
    pub bmc_proxy: Arc<ArcSwap<Option<HostPortPair>>>,

    /// If set to `true`, the server will allow changes to the `bmc_proxy` setting at runtime.
    /// Defaults to true if the server is launched with `bmc_proxy` set, false otherwise.
    /// If explicitly set to true or false, that value is respected for the lifetime of the process.
    #[serde(default)]
    pub allow_changing_bmc_proxy: Option<bool>,

    /// Minimum time between consecutive force-restarts or BMC resets initiated by SiteExplorer.
    /// Default is 1 hour.
    #[serde(
        default = "SiteExplorerConfig::default_reset_rate_limit",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub reset_rate_limit: Duration,

    /// When true, non-DPU hosts use the `HostInband` admin network segment type instead of `Admin`.
    #[serde(
        default = "SiteExplorerConfig::default_admin_segment_type_non_dpu",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub admin_segment_type_non_dpu: Arc<AtomicBool>,

    /// Whether SiteExplorer should create PowerShelf objects for explored power
    /// shelves that match an `expected_power_shelves` record. Defaults to true;
    /// set false to disable power shelf ingestion site-wide.
    #[serde(
        default = "SiteExplorerConfig::default_create_power_shelves",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub create_power_shelves: Arc<AtomicBool>,

    /// How many Power Shelves should be created in a single run.
    /// Default is 1.
    #[serde(default = "SiteExplorerConfig::default_power_shelves_created_per_run")]
    pub power_shelves_created_per_run: u64,

    /// Whether SiteExplorer should create Switch objects for explored switches
    /// that match an `expected_switches` record. Defaults to true; set false to
    /// disable switch ingestion site-wide.
    #[serde(
        default = "SiteExplorerConfig::default_create_switches",
        deserialize_with = "deserialize_arc_atomic_bool",
        serialize_with = "serialize_arc_atomic_bool"
    )]
    pub create_switches: Arc<AtomicBool>,

    /// How many Switches should be created in a single run.
    /// Default is 9.
    #[serde(default = "SiteExplorerConfig::default_switches_created_per_run")]
    pub switches_created_per_run: u64,

    /// Additional host inventory rules. The first matching site rule takes precedence over defaults.
    #[serde(
        default,
        skip_serializing_if = "HostBlueFieldRules::uses_only_defaults"
    )]
    pub host_bluefield_rules: HostBlueFieldRules,

    /// Ordered host serial sources for ExpectedMachine audits, ahead of built-in rules.
    #[serde(default, skip_serializing_if = "HostSerialRules::uses_only_defaults")]
    pub host_serial_rules: HostSerialRules,

    /// Site-wide host DPU policy. Per-host `Nic` and `Ignore` policies
    /// override it; per-host `Manage` inherits it for backward compatibility.
    /// `None` falls back to [`HostDpuPolicy::Manage`].
    ///
    /// The legacy `dpu_mode` field and values remain accepted during
    /// deserialization.
    #[serde(default, alias = "dpu_mode")]
    pub dpu_policy: Option<HostDpuPolicy>,

    /// Deprecated compatibility key. This setting is ignored; use `dpu_policy`.
    #[doc(hidden)]
    #[serde(default, rename = "force_dpu_nic_mode", skip_serializing)]
    pub deprecated_force_dpu_nic_mode: Option<bool>,

    /// Deprecated compatibility key. This setting is ignored; exploration
    /// always uses nv-redfish.
    #[doc(hidden)]
    #[serde(default, rename = "explore_mode", skip_serializing)]
    pub deprecated_explore_mode: Option<String>,
    /// Whether exploration reads drive firmware versions from each host's
    /// Redfish Storage subsystems and reports each enabled drive with a
    /// usable model and version as a `Drive_<Model>_<DriveId>` firmware
    /// inventory entry, which host firmware configuration can select. Adds
    /// one request per Storage subsystem and per drive to every exploration.
    #[serde(default)]
    pub explore_drive_firmware: bool,
}

impl From<&SiteExplorerConfig> for crate::inventory_creator::Config {
    fn from(config: &SiteExplorerConfig) -> Self {
        Self {
            create_machines: config.create_machines.clone(),
            machines_created_per_run: config.machines_created_per_run,
            machine_creation_concurrency: config.machine_creation_concurrency,
            switch_and_power_shelf_pass_interval: config.switch_and_power_shelf_pass_interval,
            machine_creation_timeout: config.machine_creation_timeout,
            create_power_shelves: config.create_power_shelves.clone(),
            power_shelves_created_per_run: config.power_shelves_created_per_run,
            create_switches: config.create_switches.clone(),
            switches_created_per_run: config.switches_created_per_run,
            admin_fnn_enabled: config.admin_fnn_enabled,
            dpu_policy: config.dpu_policy,
            retained_boot_interface_window: config.retained_boot_interface_window,
        }
    }
}

impl Default for SiteExplorerConfig {
    fn default() -> Self {
        SiteExplorerConfig {
            enabled: Self::default_enabled(),
            disable_endpoint_creation: false,
            disable_remediation: false,
            retained_boot_interface_window: None,
            admin_fnn_enabled: false,
            run_interval: Self::default_run_interval(),
            concurrent_explorations: Self::default_concurrent_explorations(),
            explorations_per_run: Self::default_explorations_per_run(),
            exploration_timeouts_before_prevent_allocations:
                Self::default_exploration_timeouts_before_prevent_allocations(),
            create_machines: Self::default_create_machines(),
            machines_created_per_run: Self::default_machines_created_per_run(),
            machine_creation_concurrency: Self::default_machine_creation_concurrency(),
            switch_and_power_shelf_pass_interval:
                Self::default_switch_and_power_shelf_pass_interval(),
            machine_creation_timeout: Self::default_machine_creation_timeout(),
            override_target_ip: None,
            override_target_port: None,
            bmc_proxy: bmc_proxy(None),
            allow_changing_bmc_proxy: None,
            reset_rate_limit: Self::default_reset_rate_limit(),
            admin_segment_type_non_dpu: Self::default_admin_segment_type_non_dpu(),
            create_power_shelves: Self::default_create_power_shelves(),
            power_shelves_created_per_run: Self::default_power_shelves_created_per_run(),
            create_switches: Self::default_create_switches(),
            switches_created_per_run: Self::default_switches_created_per_run(),
            rotate_switch_nvos_credentials: Self::default_rotate_switch_nvos_credentials(),
            host_bluefield_rules: HostBlueFieldRules::default(),
            host_serial_rules: HostSerialRules::default(),
            dpu_policy: None,
            deprecated_force_dpu_nic_mode: None,
            deprecated_explore_mode: None,
            explore_drive_firmware: false,
        }
    }
}

impl PartialEq for SiteExplorerConfig {
    fn eq(&self, other: &SiteExplorerConfig) -> bool {
        // Destructured without `..` so adding a field to the struct without
        // deciding how it compares here is a compile error, not a silent gap.
        let Self {
            enabled,
            disable_endpoint_creation,
            disable_remediation,
            retained_boot_interface_window,
            admin_fnn_enabled,
            run_interval,
            concurrent_explorations,
            explorations_per_run,
            exploration_timeouts_before_prevent_allocations,
            create_machines,
            machines_created_per_run,
            machine_creation_concurrency,
            switch_and_power_shelf_pass_interval,
            machine_creation_timeout,
            rotate_switch_nvos_credentials,
            override_target_ip,
            override_target_port,
            bmc_proxy,
            allow_changing_bmc_proxy,
            reset_rate_limit,
            admin_segment_type_non_dpu,
            create_power_shelves,
            power_shelves_created_per_run,
            create_switches,
            switches_created_per_run,
            host_bluefield_rules,
            host_serial_rules,
            dpu_policy,
            deprecated_force_dpu_nic_mode,
            deprecated_explore_mode,
            explore_drive_firmware,
        } = self;

        enabled.load(AtomicOrdering::Relaxed) == other.enabled.load(AtomicOrdering::Relaxed)
            && *disable_endpoint_creation == other.disable_endpoint_creation
            && *disable_remediation == other.disable_remediation
            && *retained_boot_interface_window == other.retained_boot_interface_window
            && *admin_fnn_enabled == other.admin_fnn_enabled
            && *run_interval == other.run_interval
            && *concurrent_explorations == other.concurrent_explorations
            && *explorations_per_run == other.explorations_per_run
            && *exploration_timeouts_before_prevent_allocations
                == other.exploration_timeouts_before_prevent_allocations
            && create_machines.load(AtomicOrdering::Relaxed)
                == other.create_machines.load(AtomicOrdering::Relaxed)
            && *machines_created_per_run == other.machines_created_per_run
            && *machine_creation_concurrency == other.machine_creation_concurrency
            && *switch_and_power_shelf_pass_interval == other.switch_and_power_shelf_pass_interval
            && *machine_creation_timeout == other.machine_creation_timeout
            && rotate_switch_nvos_credentials.load(AtomicOrdering::Relaxed)
                == other
                    .rotate_switch_nvos_credentials
                    .load(AtomicOrdering::Relaxed)
            && *override_target_ip == other.override_target_ip
            && *override_target_port == other.override_target_port
            && bmc_proxy.load_full() == other.bmc_proxy.load_full()
            && *allow_changing_bmc_proxy == other.allow_changing_bmc_proxy
            && *reset_rate_limit == other.reset_rate_limit
            && admin_segment_type_non_dpu.load(AtomicOrdering::Relaxed)
                == other
                    .admin_segment_type_non_dpu
                    .load(AtomicOrdering::Relaxed)
            && create_power_shelves.load(AtomicOrdering::Relaxed)
                == other.create_power_shelves.load(AtomicOrdering::Relaxed)
            && *power_shelves_created_per_run == other.power_shelves_created_per_run
            && create_switches.load(AtomicOrdering::Relaxed)
                == other.create_switches.load(AtomicOrdering::Relaxed)
            && *switches_created_per_run == other.switches_created_per_run
            && *host_bluefield_rules == other.host_bluefield_rules
            && *host_serial_rules == other.host_serial_rules
            && *dpu_policy == other.dpu_policy
            && *deprecated_force_dpu_nic_mode == other.deprecated_force_dpu_nic_mode
            && *deprecated_explore_mode == other.deprecated_explore_mode
            && *explore_drive_firmware == other.explore_drive_firmware
    }
}

impl SiteExplorerConfig {
    // Hard minimum of `machine_creation_timeout`.
    const MIN_MACHINE_CREATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

    // Hard maximum of `machine_creation_timeout`.
    const MAX_MACHINE_CREATION_TIMEOUT: std::time::Duration =
        std::time::Duration::from_secs(24 * 60 * 60);

    fn deserialize_machine_creation_timeout<'de, D>(
        deserializer: D,
    ) -> Result<std::time::Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let timeout: std::time::Duration = deserialize_duration(deserializer)?;
        // Reject values that leave a creation attempt without a usable deadline.
        if timeout < Self::MIN_MACHINE_CREATION_TIMEOUT
            || timeout > Self::MAX_MACHINE_CREATION_TIMEOUT
        {
            return Err(serde::de::Error::custom(
                "site_explorer.machine_creation_timeout must be at least 1s and at most 24h",
            ));
        }
        Ok(timeout)
    }

    pub const fn default_run_interval() -> std::time::Duration {
        std::time::Duration::from_secs(120)
    }

    pub fn default_enabled() -> Arc<AtomicBool> {
        Arc::new(true.into())
    }

    pub fn default_create_machines() -> Arc<AtomicBool> {
        Arc::new(true.into())
    }

    /// Redfish endpoints probed in parallel per exploration cycle. Bounds the
    /// concurrent load placed on BMCs.
    pub const fn default_concurrent_explorations() -> u64 {
        100
    }

    /// Endpoints selected for exploration per cycle. Identification and machine
    /// creation run only at the end of a completed cycle, so this trades sweep
    /// breadth against how frequently creation runs.
    pub const fn default_explorations_per_run() -> u64 {
        360
    }

    pub const fn default_exploration_timeouts_before_prevent_allocations() -> u32 {
        3
    }

    /// Machines created per completed exploration cycle. Caps ingestion rate
    /// independently of how many hosts exploration has identified.
    pub const fn default_machines_created_per_run() -> u64 {
        100
    }

    /// Managed hosts created at the same time within one cycle: a quarter of
    /// the default admission permits, so the other gated flows keep theirs.
    pub const fn default_machine_creation_concurrency() -> u64 {
        4
    }

    /// Interval of the switch and power shelf pass while hosts are being
    /// created.
    pub const fn default_switch_and_power_shelf_pass_interval() -> std::time::Duration {
        std::time::Duration::from_secs(15 * 60)
    }

    /// Deadline of one managed host creation attempt after admission: three
    /// times the 10 minute `statement_timeout` that `helm-prereqs` sets for
    /// PostgreSQL.
    pub const fn default_machine_creation_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(30 * 60)
    }

    pub fn default_rotate_switch_nvos_credentials() -> Arc<AtomicBool> {
        Arc::new(false.into())
    }

    pub const fn default_reset_rate_limit() -> Duration {
        Duration::hours(1)
    }

    pub fn default_admin_segment_type_non_dpu() -> Arc<AtomicBool> {
        Arc::new(false.into())
    }

    pub fn default_create_power_shelves() -> Arc<AtomicBool> {
        Arc::new(true.into())
    }

    pub const fn default_power_shelves_created_per_run() -> u64 {
        1
    }

    pub fn default_create_switches() -> Arc<AtomicBool> {
        Arc::new(true.into())
    }

    pub const fn default_switches_created_per_run() -> u64 {
        9
    }
}

pub fn bmc_proxy(s: Option<HostPortPair>) -> Arc<ArcSwap<Option<HostPortPair>>> {
    Arc::new(ArcSwap::new(Arc::new(s)))
}

pub fn deserialize_bmc_proxy<'de, D>(
    deserializer: D,
) -> Result<Arc<ArcSwap<Option<HostPortPair>>>, D::Error>
where
    D: Deserializer<'de>,
{
    let p = Option::deserialize(deserializer)?;
    Ok(Arc::new(ArcSwap::new(Arc::new(p))))
}

pub fn serialize_bmc_proxy<S>(
    val: &Arc<ArcSwap<Option<HostPortPair>>>,
    s: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if let Some(val) = val.load().deref().deref() {
        // Keep `HostPortPair`'s YAML map-key handling.
        val.serialize(s)
    } else {
        s.serialize_none()
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    use super::*;

    #[test]
    fn discovery_and_remediation_controls_default_to_existing_behavior() {
        scenarios!(
            run = |toml: &str| {
                let config: SiteExplorerConfig = Figment::new()
                    .merge(Toml::string(toml))
                    .extract()
                    .map_err(drop)?;
                let round_trip: SiteExplorerConfig =
                    serde_json::from_str(&serde_json::to_string(&config).map_err(drop)?)
                        .map_err(drop)?;
                assert_eq!(round_trip, config);
                Ok::<_, ()>((
                    config.disable_endpoint_creation,
                    config.disable_remediation,
                ))
            };
            "discovery and remediation are independently configurable" {
                "" => Yields((false, false)),
                "disable_endpoint_creation = true" => Yields((true, false)),
                "disable_remediation = true" => Yields((false, true)),
            }
        );
    }

    /// The range configuration loading enforces, so no creation attempt runs
    /// without a usable deadline.
    #[test]
    fn machine_creation_timeout_is_bounded_at_loading() {
        scenarios!(
            run = |timeout: &str| {
                let config_json = format!(r#"{{"machine_creation_timeout":"{timeout}"}}"#);
                serde_json::from_str::<SiteExplorerConfig>(&config_json)
                    .map(|config| config.machine_creation_timeout)
                    .map_err(drop)
            };
            "a timeout up to the hard maximum is accepted" {
                "24h" => Yields(SiteExplorerConfig::MAX_MACHINE_CREATION_TIMEOUT),
            }
            "a timeout below one second is rejected" {
                "999ms" => Fails,
            }
            "a timeout must stay within the hard maximum" {
                "86401s" => Fails,
            }
        );
    }
}
