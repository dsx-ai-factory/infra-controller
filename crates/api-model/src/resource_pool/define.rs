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
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::ParseIntError;

use ipnetwork::Ipv6Network;
use serde::{Deserialize, Serialize};

/// `ResourcePoolConfig` adds allocator selection to a pool definition without
/// changing the definition JSON stored in the database.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(from = "ResourcePoolConfigInput")]
pub struct ResourcePoolConfig {
    /// Ranges and value type, flattened into the configuration table.
    #[serde(flatten)]
    pub definition: ResourcePoolDef,
    /// Backend configuration name, such as `shared`. Omission selects Integrated.
    /// The caller resolves this name before constructing a pool selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Provider lookup name. Omission uses the logical pool name, which
    /// Integrated also requires when this field is supplied explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_pool: Option<String>,
}

impl From<ResourcePoolDef> for ResourcePoolConfig {
    fn from(definition: ResourcePoolDef) -> Self {
        Self {
            definition,
            backend: None,
            remote_pool: None,
        }
    }
}

/// `ResourcePoolConfigInput` reads the flat pool configuration before grouping
/// its definition fields. Reading these fields directly preserves the unknown
/// field errors and nested paths that the configuration loader uses for warnings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourcePoolConfigInput {
    #[serde(default)]
    ranges: Vec<Range>,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(rename = "type")]
    pool_type: ResourcePoolType,
    #[serde(default)]
    delegate_prefix_len: Option<u8>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    remote_pool: Option<String>,
}

impl From<ResourcePoolConfigInput> for ResourcePoolConfig {
    fn from(input: ResourcePoolConfigInput) -> Self {
        Self {
            definition: ResourcePoolDef {
                ranges: input.ranges,
                prefix: input.prefix,
                pool_type: input.pool_type,
                delegate_prefix_len: input.delegate_prefix_len,
            },
            backend: input.backend,
            remote_pool: input.remote_pool,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResourcePoolDef {
    #[serde(default)]
    pub ranges: Vec<Range>,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(rename = "type")]
    pub pool_type: ResourcePoolType,
    #[serde(default)]
    pub delegate_prefix_len: Option<u8>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub start: String,
    pub end: String,
    #[serde(default = "default_true")]
    pub auto_assign: bool,
}

/// `parse_integer_range_bound` reads a signed 64-bit endpoint from a pool
/// definition. Decimal and case-insensitive `0x` hexadecimal forms preserve
/// Integrated's accepted syntax, including repeated `0x` prefixes and signs
/// after those prefixes. Whitespace and values outside `i64` return the parser
/// error.
pub fn parse_integer_range_bound(value: &str) -> Result<i64, ParseIntError> {
    let value = value.to_lowercase();
    let radix = if value.starts_with("0x") { 16 } else { 10 };
    i64::from_str_radix(value.trim_start_matches("0x"), radix)
}

/// A declared range bound that cannot be read as a value of its pool type.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RangeBoundError {
    /// The bound does not parse as a value of the pool type.
    #[error("range bound `{bound}` is not a valid {pool_type:?} value")]
    InvalidBound {
        /// The bound as declared.
        bound: String,
        /// The pool type the bound was read for.
        pool_type: ResourcePoolType,
    },
    /// IPv6 prefix bounds must share one prefix length.
    #[error("range bounds `{start}` and `{end}` have different prefix lengths")]
    PrefixLengthMismatch {
        /// The declared start bound.
        start: String,
        /// The declared end bound.
        end: String,
    },
}

impl Range {
    /// Returns the first and last value this range covers in a pool of
    /// `pool_type`.
    ///
    /// `end` is exclusive, so a range whose `end` does not exceed its `start`
    /// covers no value and returns `None`. An integer bound keeps the notation
    /// it was declared in: a hexadecimal bound stays hexadecimal with the
    /// declared number of digits. IPv6 prefix bounds have no host bits set and
    /// share one prefix length. The last value is the prefix before `end`.
    pub fn inclusive_bounds(
        &self,
        pool_type: ResourcePoolType,
    ) -> Result<Option<(String, String)>, RangeBoundError> {
        let invalid = |bound: &str| RangeBoundError::InvalidBound {
            bound: bound.to_string(),
            pool_type,
        };

        match pool_type {
            ResourcePoolType::Integer => {
                let start =
                    parse_integer_range_bound(&self.start).map_err(|_| invalid(&self.start))?;
                let end = parse_integer_range_bound(&self.end).map_err(|_| invalid(&self.end))?;
                if end <= start {
                    return Ok(None);
                }
                Ok(Some((
                    format_integer_as_declared(start, &self.start),
                    format_integer_as_declared(end - 1, &self.end),
                )))
            }
            ResourcePoolType::Ipv4 => {
                let start: Ipv4Addr = self.start.parse().map_err(|_| invalid(&self.start))?;
                let end: Ipv4Addr = self.end.parse().map_err(|_| invalid(&self.end))?;
                if end <= start {
                    return Ok(None);
                }
                let last = Ipv4Addr::from(u32::from(end) - 1);
                Ok(Some((start.to_string(), last.to_string())))
            }
            ResourcePoolType::Ipv6 => {
                let start: Ipv6Addr = self.start.parse().map_err(|_| invalid(&self.start))?;
                let end: Ipv6Addr = self.end.parse().map_err(|_| invalid(&self.end))?;
                if end <= start {
                    return Ok(None);
                }
                let last = Ipv6Addr::from(u128::from(end) - 1);
                Ok(Some((start.to_string(), last.to_string())))
            }
            ResourcePoolType::Ipv6Prefix => {
                // A prefix is written as its network address, so a bound with
                // host bits set is not one.
                let aligned = |bound: &str| {
                    bound
                        .parse::<Ipv6Network>()
                        .ok()
                        .filter(|prefix| prefix.ip() == prefix.network())
                        .ok_or_else(|| invalid(bound))
                };
                let start = aligned(&self.start)?;
                let end = aligned(&self.end)?;
                let prefix_len = start.prefix();
                if end.prefix() != prefix_len {
                    return Err(RangeBoundError::PrefixLengthMismatch {
                        start: self.start.clone(),
                        end: self.end.clone(),
                    });
                }
                let first = u128::from(start.network());
                let end = u128::from(end.network());

                // Two `/0` bounds are equal, so this also keeps the shift below 128 bits.
                if end <= first {
                    return Ok(None);
                }
                let step = 1u128 << (128 - u32::from(prefix_len));
                let last = Ipv6Addr::from(end - step);
                Ok(Some((
                    format!("{}/{prefix_len}", start.network()),
                    format!("{last}/{prefix_len}"),
                )))
            }
        }
    }
}

/// Writes `value` in the notation of `declared`.
///
/// A hexadecimal bound yields `0x` and the declared number of digits. A
/// negative value has no such form and is written in decimal.
fn format_integer_as_declared(value: i64, declared: &str) -> String {
    let declared = declared.to_lowercase();
    if value >= 0 && declared.starts_with("0x") {
        let digits = declared.trim_start_matches("0x").len();
        format!("0x{value:0digits$x}")
    } else {
        value.to_string()
    }
}

#[derive(Debug, Deserialize, Serialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ResourcePoolType {
    Ipv4,
    Ipv6,
    Ipv6Prefix,
    Integer,
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;

    use super::*;

    #[test]
    fn integer_range_bounds_preserve_integrated_syntax() {
        scenarios!(
            run = |value| parse_integer_range_bound(value).map_err(drop);
            "accepted hexadecimal spellings" {
                "0X10" => Yields(16),
                "0x0x20" => Yields(32),
                "0x-1" => Yields(-1),
            }
            "sign before hexadecimal prefix is invalid" {
                "-0x1" => Fails,
            }
            "whitespace and values outside i64 are invalid" {
                " 1" => Fails,
                "9223372036854775808" => Fails,
            }
        );
    }

    #[test]
    fn range_reports_inclusive_bounds_for_each_pool_type() {
        fn bounds(first: &str, last: &str) -> Option<(String, String)> {
            Some((first.to_string(), last.to_string()))
        }

        scenarios!(
            run = |(pool_type, start, end)| Range {
                start: start.to_string(),
                end: end.to_string(),
                auto_assign: true,
            }
            .inclusive_bounds(pool_type)
            .map_err(drop);
            "the exclusive end becomes the last covered value" {
                (ResourcePoolType::Integer, "1", "100") => Yields(bounds("1", "99")),
                (ResourcePoolType::Ipv4, "10.0.0.250", "10.0.1.0") => Yields(bounds("10.0.0.250", "10.0.0.255")),
                (ResourcePoolType::Ipv6, "2001:db8::1", "2001:db8::1:0") => Yields(bounds("2001:db8::1", "2001:db8::ffff")),
                (ResourcePoolType::Ipv6Prefix, "2001:db8:0:1::/64", "2001:db8:0:4::/64") => Yields(bounds("2001:db8:0:1::/64", "2001:db8:0:3::/64")),
            }
            "an integer bound keeps its declared notation" {
                (ResourcePoolType::Integer, "0x0001", "0X7FFF") => Yields(bounds("0x0001", "0x7ffe")),
                (ResourcePoolType::Integer, "-5", "0x0") => Yields(bounds("-5", "-1")),
            }
            "a range that covers no value" {
                (ResourcePoolType::Integer, "5", "5") => Yields(None),
                (ResourcePoolType::Ipv4, "10.0.0.2", "10.0.0.1") => Yields(None),
                (ResourcePoolType::Ipv6Prefix, "::/0", "::/0") => Yields(None),
            }
            "a bound of another type or prefix length is invalid" {
                (ResourcePoolType::Integer, "1", "10.0.0.1") => Fails,
                (ResourcePoolType::Ipv4, "10.0.0.1", "2001:db8::1") => Fails,
                (ResourcePoolType::Ipv6, "2001:db8::1", "ten") => Fails,
                (ResourcePoolType::Ipv6Prefix, "2001:db8::/64", "2001:db8:1::/48") => Fails,
            }
            "an IPv6 prefix bound with host bits set is invalid" {
                (ResourcePoolType::Ipv6Prefix, "2001:db8:0:1::1/64", "2001:db8:0:3::/64") => Fails,
                (ResourcePoolType::Ipv6Prefix, "2001:db8:0:1::/64", "2001:db8:0:3::1/64") => Fails,
            }
        );
    }

    #[test]
    fn pool_config_accepts_flat_selectors_and_legacy_defaults() {
        scenarios!(
            run = |selectors| {
                let input = format!(
                    "type = \"integer\"\nranges = [{{ start = \"1\", end = \"10\" }}]\n{selectors}"
                );
                let config: ResourcePoolConfig = toml::from_str(&input)?;
                assert_eq!(config.definition, ResourcePoolDef {
                    ranges: vec![Range {
                        start: "1".to_string(),
                        end: "10".to_string(),
                        auto_assign: true,
                    }],
                    prefix: None,
                    pool_type: ResourcePoolType::Integer,
                    delegate_prefix_len: None,
                });
                let encoded = toml::to_string(&config).expect("serialize pool config");
                assert_eq!(toml::from_str::<ResourcePoolConfig>(&encoded)?, config);
                Ok::<_, toml::de::Error>((config.backend, config.remote_pool))
            };
            "legacy defaults" {
                "" => Yields((None, None)),
            }
            "configured selection" {
                "backend = \"shared\"\nremote_pool = \"provider-vnis\"" => Yields((Some("shared".to_string()), Some("provider-vnis".to_string()))),
            }
        );

        let config: ResourcePoolConfig = toml::from_str(
            r#"
type = "ipv6prefix"
prefix = "2001:db8::/48"
delegate_prefix_len = 64
"#,
        )
        .expect("IPv6 prefix configuration");
        assert_eq!(config.definition.pool_type, ResourcePoolType::Ipv6Prefix);
        assert_eq!(config.definition.prefix.as_deref(), Some("2001:db8::/48"));
        assert_eq!(config.definition.delegate_prefix_len, Some(64));
        let encoded = toml::to_string(&config).expect("serialize IPv6 prefix configuration");
        assert_eq!(
            toml::from_str::<ResourcePoolConfig>(&encoded)
                .expect("parse IPv6 prefix configuration"),
            config
        );

        let config: ResourcePoolConfig = serde_json::from_str(
            r#"{"type":"integer","prefix":null,"delegate_prefix_len":null,"backend":null,"remote_pool":null}"#,
        )
        .expect("optional fields accept JSON null");
        assert!(config.definition.ranges.is_empty());
        assert_eq!(config.definition.prefix, None);
        assert_eq!(config.definition.delegate_prefix_len, None);
        assert_eq!(config.backend, None);
        assert_eq!(config.remote_pool, None);

        scenarios!(
            run = |input| serde_json::from_str::<ResourcePoolConfig>(input).map(drop).map_err(drop);
            "required type and unique selectors" {
                r#"{}"# => Fails,
                r#"{"type":"integer","backend":null,"backend":"local"}"# => Fails,
            }
            "unknown fields" {
                r#"{"type":"integer","backed":"shared"}"# => Fails,
            }
        );
    }

    #[test]
    fn pool_selectors_do_not_change_persisted_definition_json() {
        const SNAPSHOT: &str =
            r#"{"ranges":[],"prefix":null,"type":"integer","delegate_prefix_len":null}"#;
        let definition: ResourcePoolDef =
            serde_json::from_str(SNAPSHOT).expect("legacy definition snapshot");
        let mut config = ResourcePoolConfig::from(definition);
        assert_eq!(serde_json::to_string(&config).unwrap(), SNAPSHOT);
        config.backend = Some("shared".to_string());
        config.remote_pool = Some("provider-vnis".to_string());
        assert_eq!(serde_json::to_string(&config.definition).unwrap(), SNAPSHOT);

        scenarios!(
            run = |input| serde_json::from_str::<ResourcePoolDef>(input).map(drop).map_err(drop);
            "snapshot readers reject config selectors" {
                r#"{"type":"integer","backend":"shared"}"# => Fails,
                r#"{"type":"integer","remote_pool":"provider-vnis"}"# => Fails,
            }
        );
    }
}
