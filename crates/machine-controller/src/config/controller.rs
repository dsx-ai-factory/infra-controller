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

use carbide_state_controller_common::config::StateControllerConfig;
use carbide_utils::config::{as_duration, as_option_duration, as_std_duration};
use chrono::Duration;
use duration_str::deserialize_duration_chrono;
use serde::{Deserialize, Serialize};

fn deserialize_option_positive_duration_chrono<'de, D>(
    deserializer: D,
) -> Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            let duration = duration_str::parse_chrono(&value).map_err(serde::de::Error::custom)?;
            if duration <= Duration::zero() {
                return Err(serde::de::Error::custom(
                    "duration must be greater than zero",
                ));
            }
            Ok(duration)
        })
        .transpose()
}

/// Deserializes a recurring interval and rejects zero or negative durations.
fn deserialize_positive_duration_chrono<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let duration = deserialize_duration_chrono(deserializer)?;
    if duration <= Duration::zero() {
        return Err(serde::de::Error::custom(
            "duration must be greater than zero",
        ));
    }

    Ok(duration)
}

/// Hard maximum for the BIOS
/// settle timeout, below the
/// BootConfiguring SLA.
const BIOS_APPLY_SETTLE_TIMEOUT_MAX_MINUTES: i64 = 60;

/// Hard maximum for the first
/// DPU restart delay.
const DPU_FIRST_RESTART_DELAY_MAX_MINUTES: i64 = 30;

fn at_most<E: serde::de::Error>(duration: Duration, max_minutes: i64) -> Result<Duration, E> {
    if duration > Duration::minutes(max_minutes) {
        return Err(E::custom(format!(
            "duration must be at most {max_minutes} minutes"
        )));
    }
    Ok(duration)
}

/// Positive and at most the
/// settle timeout maximum.
fn deserialize_bios_apply_settle_timeout<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    at_most(
        deserialize_positive_duration_chrono(deserializer)?,
        BIOS_APPLY_SETTLE_TIMEOUT_MAX_MINUTES,
    )
}

/// Positive and at most the
/// restart delay maximum.
fn deserialize_dpu_first_restart_delay<'de, D>(
    deserializer: D,
) -> Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_option_positive_duration_chrono(deserializer)?
        .map(|duration| at_most(duration, DPU_FIRST_RESTART_DELAY_MAX_MINUTES))
        .transpose()
}

/// MachineStateController related config.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MachineStateControllerConfig {
    /// Common state controller configs
    #[serde(default = "StateControllerConfig::default")]
    pub controller: StateControllerConfig,

    /// Total budget for one managed-host SPDM attester selection, including profile
    /// lookup, client creation and both Redfish reads. Defaults to 30 seconds;
    /// accepts positive durations up to three minutes. The enclosing controller
    /// deadline can expire earlier. Changes require an API restart.
    #[serde(
        default = "MachineStateControllerConfig::spdm_attester_selection_timeout_default",
        deserialize_with = "MachineStateControllerConfig::deserialize_spdm_attester_selection_timeout",
        serialize_with = "as_std_duration"
    )]
    pub spdm_attester_selection_timeout: std::time::Duration,

    /// How long should we wait before a DPU goes down for sure.
    #[serde(
        default = "MachineStateControllerConfig::dpu_wait_time_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub dpu_wait_time: Duration,
    /// How long to wait for after power down before power on the machine.
    #[serde(
        default = "MachineStateControllerConfig::power_down_wait_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub power_down_wait: Duration,
    /// After how much time, state machine should retrigger reboot if machine does not call back.
    #[serde(
        default = "MachineStateControllerConfig::failure_retry_time_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub failure_retry_time: Duration,
    /// How long to wait for a health report from the DPU before we assume it's down
    #[serde(
        default = "MachineStateControllerConfig::dpu_up_threshold_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub dpu_up_threshold: Duration,
    /// Duration after which a host is considered unhealthy if scout hasn't reported back
    #[serde(
        default = "MachineStateControllerConfig::scout_reporting_timeout_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub scout_reporting_timeout: Duration,
    /// How long a host may remain in WaitingForMeasurements before being
    /// escalated to Failed. A healthy fleet completes this state in minutes,
    /// so a generous ceiling still catches hosts that are silently stuck.
    #[serde(
        default = "MachineStateControllerConfig::waiting_for_measurements_timeout_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub waiting_for_measurements_timeout: Duration,
    /// How long to wait for UEFI boot to complete after rebooting a host
    #[serde(
        default = "MachineStateControllerConfig::uefi_boot_wait_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub uefi_boot_wait: Duration,
    /// Retry budget for automated host boot-configuration convergence, shared
    /// across BIOS recovery and boot-order verification. The field name is
    /// retained for configuration compatibility.
    #[serde(default = "MachineStateControllerConfig::max_bios_config_retries_default")]
    pub max_bios_config_retries: u32,
    /// Allow new full-lockdown recovery states on Lenovo GB300 (LenovoAMI
    /// HG635N_V2) and Lenovo XCC ThinkSystem SR680a V3. Enable only after
    /// all state readers support RestoreFullLockdown. Disabling new entries
    /// does not stop recovery already in progress. See the host firmware guide
    /// for the additional state-drain requirements before an older-code rollback.
    #[serde(default)]
    pub full_lockdown_recovery_enabled: bool,
    /// Queue ordinary instance reboots for the machine controller. Defaults to false,
    /// preserving synchronous API reboots. Saved requests still reconcile when disabled.
    /// Every controller must preserve the full stored `InstanceReboot` owner,
    /// including both attempt timestamps. Older controllers cannot update a
    /// retried request when their serialized owner omits its earlier timestamp.
    /// Enable only after all controllers have been upgraded,
    /// [guarded recovery](https://github.com/dsx-ai-factory/infra-controller/issues/8942) lands,
    /// and [power coordination](https://github.com/dsx-ai-factory/infra-controller/issues/8940)
    /// is implemented and qualified.
    /// Attempted records missing the original worker reservation need intervention.
    /// Before an older-code rollback, remove this key and restart every writer on
    /// compatible Core to stop new requests. Then reconcile pending requests and remove
    /// or replace every retained InstanceReboot record, including settled records.
    /// Older strict config readers reject the key even when it is false.
    #[serde(default)]
    pub instance_reboot_queue_enabled: bool,
    /// How long PollingBiosSetup may sit on Ok(false) before escalating into
    /// HandleBiosJobFailure recovery.
    #[serde(
        default = "MachineStateControllerConfig::polling_bios_setup_stuck_threshold_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub polling_bios_setup_stuck_threshold: Duration,
    /// How long a verified desired boot interface may go before the controller
    /// compares it with Redfish again.
    #[serde(
        default = "MachineStateControllerConfig::boot_interface_observation_interval_default",
        deserialize_with = "deserialize_positive_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub boot_interface_observation_interval: Duration,
    /// Longest wait for the host
    /// to boot after a BIOS
    /// reboot before PollingBiosSetup
    /// finishes anyway.
    #[serde(
        default = "MachineStateControllerConfig::bios_apply_settle_timeout_default",
        deserialize_with = "deserialize_bios_apply_settle_timeout",
        serialize_with = "as_duration"
    )]
    pub bios_apply_settle_timeout: Duration,
    /// Delay before the first DPU
    /// restart; unset keeps five minutes.
    #[serde(
        default,
        deserialize_with = "deserialize_dpu_first_restart_delay",
        serialize_with = "as_option_duration"
    )]
    pub dpu_first_restart_delay: Option<Duration>,
}

impl MachineStateControllerConfig {
    // Keep a single inventory check within the controller's default three-minute budget.
    const MAX_SPDM_ATTESTER_SELECTION_TIMEOUT: std::time::Duration =
        std::time::Duration::from_secs(3 * 60);

    fn deserialize_spdm_attester_selection_timeout<'de, D>(
        deserializer: D,
    ) -> Result<std::time::Duration, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let timeout: std::time::Duration = duration_str::deserialize_duration(deserializer)?;
        // Reject values that disable the local bound before the controller starts.
        if timeout.is_zero() || timeout > Self::MAX_SPDM_ATTESTER_SELECTION_TIMEOUT {
            return Err(serde::de::Error::custom(
                "machine_state_controller.spdm_attester_selection_timeout must be greater than 0s and at most 3m",
            ));
        }
        Ok(timeout)
    }

    /// Default total budget for a managed-host SPDM attester selection.
    fn spdm_attester_selection_timeout_default() -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_default() -> Self {
        Self {
            dpu_wait_time: Duration::seconds(1),
            power_down_wait: Duration::seconds(1),
            failure_retry_time: Duration::seconds(1),
            dpu_up_threshold: Duration::weeks(52),
            controller: StateControllerConfig::default(),
            spdm_attester_selection_timeout: Self::spdm_attester_selection_timeout_default(),
            scout_reporting_timeout: Duration::weeks(52),
            waiting_for_measurements_timeout: Duration::weeks(52),
            uefi_boot_wait: Duration::seconds(0),
            max_bios_config_retries: MachineStateControllerConfig::max_bios_config_retries_default(
            ),
            full_lockdown_recovery_enabled: false,
            instance_reboot_queue_enabled: false,
            polling_bios_setup_stuck_threshold:
                MachineStateControllerConfig::polling_bios_setup_stuck_threshold_default(),
            // Keep periodic Redfish reads out of unrelated controller tests.
            // Focused tests explicitly age the observation they exercise.
            boot_interface_observation_interval: Duration::weeks(52),
            bios_apply_settle_timeout:
                MachineStateControllerConfig::bios_apply_settle_timeout_default(),
            dpu_first_restart_delay: None,
        }
    }

    pub fn dpu_wait_time_default() -> Duration {
        Duration::minutes(5)
    }

    pub fn power_down_wait_default() -> Duration {
        Duration::minutes(2)
    }

    pub fn failure_retry_time_default() -> Duration {
        Duration::minutes(90)
    }

    pub fn dpu_up_threshold_default() -> Duration {
        Duration::minutes(5)
    }

    fn scout_reporting_timeout_default() -> Duration {
        Duration::minutes(5)
    }

    pub fn waiting_for_measurements_timeout_default() -> Duration {
        Duration::hours(4)
    }

    pub fn uefi_boot_wait_default() -> Duration {
        Duration::minutes(5)
    }

    pub fn max_bios_config_retries_default() -> u32 {
        3
    }

    pub fn polling_bios_setup_stuck_threshold_default() -> Duration {
        Duration::minutes(15)
    }

    /// Default cadence for rechecking an already-verified boot interface.
    pub fn boot_interface_observation_interval_default() -> Duration {
        Duration::minutes(10)
    }

    /// Default BIOS settle timeout.
    pub fn bios_apply_settle_timeout_default() -> Duration {
        Duration::minutes(20)
    }
}

impl Default for MachineStateControllerConfig {
    fn default() -> Self {
        Self {
            controller: StateControllerConfig::default(),
            spdm_attester_selection_timeout: Self::spdm_attester_selection_timeout_default(),
            dpu_wait_time: MachineStateControllerConfig::dpu_wait_time_default(),
            power_down_wait: MachineStateControllerConfig::power_down_wait_default(),
            failure_retry_time: MachineStateControllerConfig::failure_retry_time_default(),
            dpu_up_threshold: MachineStateControllerConfig::dpu_up_threshold_default(),
            scout_reporting_timeout: MachineStateControllerConfig::scout_reporting_timeout_default(
            ),
            waiting_for_measurements_timeout:
                MachineStateControllerConfig::waiting_for_measurements_timeout_default(),
            uefi_boot_wait: MachineStateControllerConfig::uefi_boot_wait_default(),
            max_bios_config_retries: MachineStateControllerConfig::max_bios_config_retries_default(
            ),
            full_lockdown_recovery_enabled: false,
            instance_reboot_queue_enabled: false,
            polling_bios_setup_stuck_threshold:
                MachineStateControllerConfig::polling_bios_setup_stuck_threshold_default(),
            boot_interface_observation_interval:
                MachineStateControllerConfig::boot_interface_observation_interval_default(),
            bios_apply_settle_timeout:
                MachineStateControllerConfig::bios_apply_settle_timeout_default(),
            dpu_first_restart_delay: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct SettleTimeout {
        #[serde(deserialize_with = "deserialize_bios_apply_settle_timeout")]
        value: Duration,
    }

    #[derive(Debug, Deserialize)]
    struct FirstRestartDelay {
        #[serde(default, deserialize_with = "deserialize_dpu_first_restart_delay")]
        value: Option<Duration>,
    }

    #[test]
    fn bios_apply_settle_timeout_is_bounded() {
        let parse = |value: &str| {
            serde_json::from_str::<SettleTimeout>(&format!(r#"{{"value":"{value}"}}"#))
                .map(|parsed| parsed.value)
        };
        assert_eq!(parse("60m").unwrap(), Duration::minutes(60));
        assert!(parse("61m").is_err());
        assert!(parse("0s").is_err());
    }

    #[test]
    fn dpu_first_restart_delay_is_bounded() {
        let parse =
            |json: &str| serde_json::from_str::<FirstRestartDelay>(json).map(|parsed| parsed.value);
        assert_eq!(parse("{}").unwrap(), None);
        assert_eq!(
            parse(r#"{"value":"30m"}"#).unwrap(),
            Some(Duration::minutes(30))
        );
        assert!(parse(r#"{"value":"31m"}"#).is_err());
        assert!(parse(r#"{"value":"0s"}"#).is_err());
    }
}
