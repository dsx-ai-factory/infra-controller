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

use carbide_utils::config::as_std_duration;
use duration_str::deserialize_duration;
use model::ib::{IBMtu, IBRateLimit, IBServiceLevel};
use serde::{Deserialize, Deserializer, Serialize};

const MAX_IB_PARTITION_PER_TENANT: i32 = 31;

/// InfiniBand fabric manager configuration.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IBFabricConfig {
    /// Maximum InfiniBand partitions per tenant (1-31).
    #[serde(
        default = "IBFabricConfig::default_max_partition_per_tenant",
        deserialize_with = "IBFabricConfig::deserialize_max_partition"
    )]
    pub max_partition_per_tenant: i32,

    /// Enables InfiniBand fabric management.
    #[serde(default)]
    pub enabled: bool,

    /// Whether a fabric configuration that does not
    /// adhere to security requirements for tenant
    /// isolation and infrastructure protection is
    /// allowed.
    #[serde(default)]
    pub allow_insecure: bool,

    /// Maximum transmission unit for InfiniBand fabric traffic: `2` (2 KiB)
    /// or `4` (4 KiB, the default). Byte values such as `2048` are rejected.
    #[serde(
        default = "IBMtu::default",
        deserialize_with = "IBFabricConfig::deserialize_mtu"
    )]
    pub mtu: IBMtu,

    /// Rate limit for InfiniBand fabric traffic.
    #[serde(
        default = "IBRateLimit::default",
        deserialize_with = "IBFabricConfig::deserialize_rate_limit"
    )]
    pub rate_limit: IBRateLimit,

    /// Quality of service level for InfiniBand
    /// packets.
    #[serde(
        default = "IBServiceLevel::default",
        deserialize_with = "IBFabricConfig::deserialize_service_level"
    )]
    pub service_level: IBServiceLevel,

    /// The interval at which ib fabric monitor runs in seconds.
    /// Defaults to 1 Minute if not specified.
    #[serde(
        default = "IBFabricConfig::default_fabric_monitor_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub fabric_monitor_run_interval: std::time::Duration,
}

impl Default for IBFabricConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_partition_per_tenant: Self::default_max_partition_per_tenant(),
            allow_insecure: false,
            mtu: IBMtu::default(),
            rate_limit: IBRateLimit::default(),
            service_level: IBServiceLevel::default(),
            fabric_monitor_run_interval: Self::default_fabric_monitor_run_interval(),
        }
    }
}

impl IBFabricConfig {
    pub const fn default_max_partition_per_tenant() -> i32 {
        MAX_IB_PARTITION_PER_TENANT
    }

    pub const fn default_fabric_monitor_run_interval() -> std::time::Duration {
        std::time::Duration::from_secs(60)
    }

    pub fn deserialize_max_partition<'de, D>(deserializer: D) -> Result<i32, D::Error>
    where
        D: Deserializer<'de>,
    {
        let max_pkey = i32::deserialize(deserializer)?;

        match max_pkey {
            1..=31 => Ok(max_pkey),
            _ => Err(serde::de::Error::custom("invalid max partition per tenant")),
        }
    }

    pub fn deserialize_mtu<'de, D>(deserializer: D) -> Result<IBMtu, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mtu = i32::deserialize(deserializer)?;

        IBMtu::try_from(mtu).map_err(serde::de::Error::custom)
    }

    pub fn deserialize_rate_limit<'de, D>(deserializer: D) -> Result<IBRateLimit, D::Error>
    where
        D: Deserializer<'de>,
    {
        let rate_limit = i32::deserialize(deserializer)?;

        IBRateLimit::try_from(rate_limit).map_err(serde::de::Error::custom)
    }

    pub fn deserialize_service_level<'de, D>(deserializer: D) -> Result<IBServiceLevel, D::Error>
    where
        D: Deserializer<'de>,
    {
        let service_level = i32::deserialize(deserializer)?;

        IBServiceLevel::try_from(service_level).map_err(serde::de::Error::custom)
    }
}

/// Selects how NICo authenticates to a fabric's UFM endpoint when the setting is explicit.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum UfmAuthMode {
    /// Authenticate with the default SPIFFE client certificate files.
    ClientCertificate,
    /// Authenticate with the stored credential password as a UFM token.
    Token,
}

/// Settings related to an IB fabric
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IbFabricDefinition {
    /// UFM endpoint address
    /// These need to be fully qualified, e.g. https://1.2.3.4:443
    ///
    /// Note: Currently only a single endpoint is accepted.
    /// This limitation might be lifted in the future
    pub endpoints: Vec<String>,
    /// Explicit UFM authentication method. Omission preserves credential-based selection.
    #[serde(default)]
    pub auth: Option<UfmAuthMode>,
    /// pkey ranges used for the fabric
    /// Note that editing the pkey ranges will never shrink the currently defined
    /// ranges. It can only be used to expand the range
    pub pkeys: Vec<model::resource_pool::define::Range>,
    /// Name from `resource_pool_backends` for this fabric's PKeys. When enabled,
    /// the fabric inherits both omitted selectors from its ordinary PKey pool
    /// if declared. Otherwise the default backend is Integrated. Explicit
    /// selectors must agree with that pool only when the fabric is enabled.
    #[serde(default)]
    pub backend: Option<String>,
    /// Provider lookup name. Defaults to `ib_fabrics.<fabric>.pkey` unless
    /// inherited from the ordinary pool. Integrated requires that logical name.
    #[serde(default)]
    pub remote_pool: Option<String>,
    /// Timeout for each I/O step of a request to this fabric's UFM, such as
    /// `"30s"`; 10 seconds when omitted. It applies separately to opening a
    /// connection (the TCP connect and, for HTTPS, the TLS handshake), to each
    /// read and to each write. A read or write timer starts when that step
    /// starts waiting and resets once data moves, so the value bounds how long
    /// UFM may stay silent, not how long a request takes: a response that keeps
    /// sending data can take longer, and no deadline covers a whole request.
    ///
    /// It must be from [`MIN_REQUEST_TIMEOUT`] to [`MAX_REQUEST_TIMEOUT`]; a
    /// value outside that range is rejected at startup. A monitor pass makes
    /// several UFM requests per fabric one after another, and one more for each
    /// partition, so a UFM that stalls each of them holds a pass for that many
    /// times this value. Passes do not overlap: one that runs past
    /// `fabric_monitor_run_interval` delays the next. Partition operations and
    /// API handlers use the same client and timeout. Raise it for a UFM that
    /// answers slowly, for example during its periodic fabric analysis. Core
    /// reads this value only at startup, so a change takes effect after Core
    /// restarts.
    #[serde(
        default = "IbFabricDefinition::default_request_timeout",
        deserialize_with = "IbFabricDefinition::deserialize_request_timeout",
        serialize_with = "as_std_duration"
    )]
    pub request_timeout: std::time::Duration,
}

/// Smallest accepted `request_timeout`. A shorter value would fail requests to
/// a healthy UFM, and the configuration writes durations in whole seconds, so
/// a sub-second value would read back as `0s`.
pub const MIN_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// Largest accepted `request_timeout`; a larger value is a configuration error.
/// It covers the 8 to 31 second answers of a UFM during its fabric analysis
/// (#10532) with room to spare, and keeps one stalled I/O step within one
/// default `fabric_monitor_run_interval`.
pub const MAX_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

impl IbFabricDefinition {
    /// The `request_timeout` of a fabric definition that omits it: 10 seconds,
    /// the limit the UFM client used before the setting existed.
    pub const fn default_request_timeout() -> std::time::Duration {
        std::time::Duration::from_secs(10)
    }

    /// Rejects a timeout outside [`MIN_REQUEST_TIMEOUT`] to
    /// [`MAX_REQUEST_TIMEOUT`] before it becomes active.
    fn deserialize_request_timeout<'de, D>(deserializer: D) -> Result<std::time::Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        let timeout: std::time::Duration = deserialize_duration(deserializer)?;
        if !(MIN_REQUEST_TIMEOUT..=MAX_REQUEST_TIMEOUT).contains(&timeout) {
            return Err(serde::de::Error::custom(format!(
                "request_timeout must be from {}s to {}s, got {timeout:?}",
                MIN_REQUEST_TIMEOUT.as_secs(),
                MAX_REQUEST_TIMEOUT.as_secs()
            )));
        }
        Ok(timeout)
    }
}

#[cfg(test)]
mod test {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    use super::*;

    /// Verifies optional fabric settings preserve legacy defaults and reject unsupported values.
    #[test]
    fn fabric_definition_preserves_pool_selectors_and_legacy_pkeys() {
        scenarios!(
            run = |settings| {
                let input = format!(
                    "endpoints = [\"https://ufm.example\"]\npkeys = [{{ start = \"1\", end = \"100\" }}]\n{settings}"
                );
                let config: IbFabricDefinition = Figment::new()
                    .merge(Toml::string(&input))
                    .extract()
                    .map_err(drop)?;
                assert_eq!(config.endpoints, vec!["https://ufm.example"]);
                assert_eq!(config.pkeys, vec![model::resource_pool::define::Range {
                    start: "1".to_string(),
                    end: "100".to_string(),
                    auto_assign: true,
                }]);
                Ok::<_, ()>((config.auth, config.backend, config.remote_pool))
            };
            // Omission must remain distinguishable from either explicit authentication mode.
            "legacy defaults" {
                "" => Yields((None, None, None)),
            }
            // Certificate mode must parse without creating an implicit default for older sites.
            "client certificate authentication" {
                "auth = \"client_certificate\"" => Yields((Some(UfmAuthMode::ClientCertificate), None, None)),
            }
            // Token mode must parse separately so runtime validation can require a token.
            "token authentication" {
                "auth = \"token\"" => Yields((Some(UfmAuthMode::Token), None, None)),
            }
            // Pool selectors remain independent of the new authentication setting.
            "configured selection" {
                "backend = \"shared\"\nremote_pool = \"provider-pkeys\"" => Yields((None, Some("shared".to_string()), Some("provider-pkeys".to_string()))),
            }
            // Misspelled pool settings must continue to fail under deny_unknown_fields.
            "unknown selector" {
                "bakend = \"shared\"" => Fails,
            }
            // Serde must reject authentication values outside the two supported modes.
            "unsupported authentication" {
                "auth = \"password\"" => Fails,
            }
        );
    }

    /// Verifies the UFM request timeout keeps the previous fixed limit by default
    /// and rejects a zero limit.
    #[test]
    fn fabric_definition_request_timeout() {
        scenarios!(
            run = |setting| {
                let input = format!(
                    "endpoints = [\"https://ufm.example\"]\npkeys = []\n{setting}"
                );
                Figment::new()
                    .merge(Toml::string(&input))
                    .extract::<IbFabricDefinition>()
                    .map(|config| config.request_timeout)
                    .map_err(drop)
            };
            // Existing sites keep the previous fixed 10 second limit.
            "omitted" {
                "" => Yields(std::time::Duration::from_secs(10)),
            }
            // Operators can raise the limit for a slow UFM.
            "configured" {
                "request_timeout = \"45s\"" => Yields(std::time::Duration::from_secs(45)),
            }
            // Both bounds are accepted.
            "bounds" {
                "request_timeout = \"1s\"" => Yields(MIN_REQUEST_TIMEOUT),
                "request_timeout = \"60s\"" => Yields(MAX_REQUEST_TIMEOUT),
            }
            // Zero, a sub-second value and one above the maximum are rejected at startup.
            "out of range" {
                "request_timeout = \"0s\"" => Fails,
                "request_timeout = \"500ms\"" => Fails,
                "request_timeout = \"61s\"" => Fails,
            }
        );
    }

    #[test]
    fn parse_ib_fabric() {
        let toml = r#"
rate_limit = 300
enabled = true
max_partition_per_tenant = 3
        "#;
        let ib_fabric_config: IBFabricConfig =
            Figment::new().merge(Toml::string(toml)).extract().unwrap();

        println!("{ib_fabric_config:?}");

        assert_eq!(
            <IBMtu as std::convert::Into<i32>>::into(ib_fabric_config.mtu),
            4
        );
        assert_eq!(
            <IBRateLimit as std::convert::Into<i32>>::into(ib_fabric_config.rate_limit),
            300
        );
        assert_eq!(
            <IBServiceLevel as std::convert::Into<i32>>::into(ib_fabric_config.service_level),
            0
        );
        assert!(ib_fabric_config.enabled);
        assert_eq!(ib_fabric_config.max_partition_per_tenant, 3);
    }

    #[test]
    fn ib_config_validates_mtu_values() {
        scenarios!(
            run = |mtu| {
                Figment::new()
                    .merge(Toml::string(&format!("mtu = {mtu}")))
                    .extract::<IBFabricConfig>()
                    .map(|config| config.mtu)
                    .map_err(drop)
            };
            "operator MTU codes are accepted and byte values are rejected" {
                2 => Yields(IBMtu(2)),
                2048 => Fails,
                4096 => Fails,
            }
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // complains about figma::Error which we don't control
    fn deserialize_serialize_ib_config() {
        // An empty config matches the default object
        let deserialized_empty: IBFabricConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            IBFabricConfig::default(),
            deserialized_empty,
            "Empty IBFabricConfig does not match default"
        );
        assert!(!deserialized_empty.enabled);

        let value_input = IBFabricConfig {
            enabled: true,
            allow_insecure: false,
            max_partition_per_tenant: 1,
            mtu: IBMtu(2),
            rate_limit: IBRateLimit(10),
            service_level: IBServiceLevel(2),
            fabric_monitor_run_interval: std::time::Duration::from_secs(33),
        };

        let value_json = serde_json::to_string(&value_input).unwrap();
        let value_output: IBFabricConfig = serde_json::from_str(&value_json).unwrap();

        assert_eq!(value_output, value_input);

        let value_json = r#"{"enabled": true, "max_partition_per_tenant": 2, "mtu": 4, "rate_limit": 20, "service_level": 10}"#;
        let value_output: IBFabricConfig = serde_json::from_str(value_json).unwrap();

        assert_eq!(
            value_output,
            IBFabricConfig {
                enabled: true,
                allow_insecure: false,
                max_partition_per_tenant: 2,
                mtu: IBMtu(4),
                rate_limit: IBRateLimit(20),
                service_level: IBServiceLevel(10),
                fabric_monitor_run_interval: std::time::Duration::from_secs(60),
            }
        );

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "Test.toml",
                r#"
                enabled=true
            "#,
            )?;
            let config: IBFabricConfig = Figment::new()
                .merge(Toml::file("Test.toml"))
                .extract()
                .unwrap();

            assert!(config.enabled);
            assert!(!config.allow_insecure);
            assert_eq!(config.max_partition_per_tenant, MAX_IB_PARTITION_PER_TENANT);
            assert_eq!(config.mtu, IBMtu::default());
            assert_eq!(config.rate_limit, IBRateLimit::default());
            assert_eq!(config.service_level, IBServiceLevel::default());
            assert_eq!(
                config.fabric_monitor_run_interval,
                IBFabricConfig::default_fabric_monitor_run_interval()
            );
            Ok(())
        });
    }
}
