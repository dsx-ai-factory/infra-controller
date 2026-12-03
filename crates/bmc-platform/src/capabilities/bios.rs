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

use std::collections::BTreeMap;

use async_trait::async_trait;
use nv_redfish::core::Bmc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BootInterfaceSelector, DriverOutcome, IpAddressFamily, OpCx, PlatformError};

/// BIOS attribute names and values.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BiosSettings {
    /// BIOS attribute values by attribute name; nulls are omitted.
    pub attributes: BTreeMap<String, Value>,
}

/// One BIOS attribute whose reported value differs from the expectation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BiosDiff {
    /// Attribute name.
    pub key: String,
    /// Value NICo wants.
    pub expected: Value,
    /// Value the BMC reports; `None` when the BMC does not expose the attribute.
    pub actual: Option<Value>,
}

/// Whether expected BIOS settings are applied, with every difference.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BiosStatus {
    /// True when `differences` is empty.
    pub is_applied: bool,
    /// Expected attributes whose current value differs.
    pub differences: Vec<BiosDiff>,
}

/// Names the BIOS attributes a driver writes itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BiosAttributePattern {
    /// Matches the attribute with exactly this name.
    Exact(&'static str),
    /// Matches every attribute whose name starts with this text.
    Prefix(&'static str),
    /// Matches every attribute whose name contains this text.
    Contains(&'static str),
}

impl BiosAttributePattern {
    pub fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(pattern) => name == *pattern,
            Self::Prefix(pattern) => name.starts_with(pattern),
            Self::Contains(pattern) => name.contains(pattern),
        }
    }
}

/// The BIOS attributes drivers write themselves, which a profile never overrides.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FixedBiosSettings {
    pub patterns: Vec<BiosAttributePattern>,
}

impl FixedBiosSettings {
    pub fn new(patterns: impl IntoIterator<Item = BiosAttributePattern>) -> Self {
        Self {
            patterns: patterns.into_iter().collect(),
        }
    }

    /// Whether any pattern matches the attribute `name`.
    pub fn covers(&self, name: &str) -> bool {
        self.patterns.iter().any(|pattern| pattern.matches(name))
    }

    /// Adds the patterns of `other` not already listed.
    pub fn extend(&mut self, other: Self) {
        for pattern in other.patterns {
            if !self.patterns.contains(&pattern) {
                self.patterns.push(pattern);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn covered_keys<'a, V>(&self, settings: &'a BTreeMap<String, V>) -> Vec<&'a str> {
        settings
            .keys()
            .map(String::as_str)
            .filter(|name| self.covers(name))
            .collect()
    }
}

/// BIOS setup for machine provisioning.
///
/// Each driver knows the BIOS settings its platform needs; callers pass only
/// their own profile for the model, which never overrides them. Every operation
/// defaults to delegating to [`Self::standard`], except
/// [`Self::clear_uefi_password`], which goes through the driver's own
/// [`Self::change_uefi_password`]; a driver implements only the operations its
/// platform deviates on.
#[async_trait]
pub trait Bios<B: Bmc>: Send + Sync {
    /// The driver every operation this driver does not implement delegates to.
    ///
    /// Vendor and model drivers return the capability's standard driver and
    /// implement only their deviations. The standard driver implements every
    /// operation and returns `self`.
    fn standard(&self) -> &dyn Bios<B>;

    /// The BIOS attributes this driver writes itself; the default is empty.
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::default()
    }

    /// Whether this driver requires and verifies the BIOS prerequisites for
    /// IPv6 HTTP boot, including attributes firmware has not reported yet.
    fn supports_ipv6_http_boot(&self) -> bool {
        false
    }

    /// Stages the platform's BIOS settings and `profile` for the next reset,
    /// including infinite boot on platforms that have the setting and a TPM
    /// clear on platforms whose setup clears the TPM. The BIOS performs a TPM
    /// clear on the next boot and resets the request, so [`Self::status`] does
    /// not compare it.
    ///
    /// `boot_interface` is the host interface boot order setup will put first,
    /// or `None` on a host without one; platforms whose boot order reads BIOS
    /// settings stage them here so the reset that applies them precedes boot
    /// order setup.
    async fn apply(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().apply(cx, profile, boot_interface).await
    }

    /// Whether the platform's BIOS settings and `profile` are in effect for
    /// `boot_interface`, with every difference.
    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
    ) -> Result<BiosStatus, PlatformError> {
        self.standard().status(cx, profile, boot_interface).await
    }

    /// Apply family-specific boot prerequisites. IPv4 retains `apply`; a
    /// driver must explicitly implement IPv6 rather than treating its required
    /// settings as optional site-profile attributes.
    async fn apply_for_family(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> Result<DriverOutcome, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.apply(cx, profile, boot_interface).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }

    /// Read back family-specific prerequisites without weakening the driver's
    /// reserved settings. IPv4 retains `status`; IPv6 requires an opted-in driver.
    async fn status_for_family(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> Result<BiosStatus, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.status(cx, profile, boot_interface).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }

    /// Restores the BIOS defaults.
    async fn reset(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        self.standard().reset(cx).await
    }

    /// Discards settings staged for the next reset.
    async fn clear_pending(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        self.standard().clear_pending(cx).await
    }

    /// Changes the UEFI administrator password; the driver knows the BIOS's password slot.
    async fn change_uefi_password(
        &self,
        cx: &OpCx<'_, B>,
        current_password: &str,
        new_password: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard()
            .change_uefi_password(cx, current_password, new_password)
            .await
    }

    /// Clears the UEFI administrator password by changing it to an empty one.
    async fn clear_uefi_password(
        &self,
        cx: &OpCx<'_, B>,
        current_password: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        self.change_uefi_password(cx, current_password, "").await
    }

    /// Requests that the BIOS clear the TPM on the next boot.
    async fn clear_tpm(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        self.standard().clear_tpm(cx).await
    }

    /// Requests that the BIOS reset its NVRAM, which takes effect on the next
    /// boot.
    async fn clear_nvram(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        self.standard().clear_nvram(cx).await
    }

    /// Whether the BIOS retries booting indefinitely; `None` when the platform
    /// has no such setting or the BIOS does not report it.
    async fn infinite_boot_enabled(&self, cx: &OpCx<'_, B>) -> Result<Option<bool>, PlatformError> {
        self.standard().infinite_boot_enabled(cx).await
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    fn fixed() -> FixedBiosSettings {
        FixedBiosSettings::new([
            BiosAttributePattern::Exact("BootMode"),
            BiosAttributePattern::Prefix("IPv4HTTPSupport"),
            BiosAttributePattern::Contains("DisableOptionROM"),
        ])
    }

    #[test]
    fn covers_matches_each_pattern_kind() {
        value_scenarios!(run = |name: &str| fixed().covers(name);
            "exact" {
                "BootMode" => true,
                "BootModeX" => false,
                "XBootMode" => false,
            }
            "prefix" {
                "IPv4HTTPSupport" => true,
                "IPv4HTTPSupport_009F" => true,
                "Old_IPv4HTTPSupport" => false,
            }
            "contains" {
                "Pcie6DisableOptionROM" => true,
                "Socket0Pcie6DisableOptionROM_1" => true,
                "DisableOptionRO" => false,
            }
            "other" {
                "NumaNodesPerSocket" => false,
                "" => false,
            }
        );
    }

    #[test]
    fn extend_adds_only_new_patterns() {
        let mut settings = fixed();
        settings.extend(FixedBiosSettings::new([
            BiosAttributePattern::Exact("BootMode"),
            BiosAttributePattern::Exact("SerialComm"),
        ]));
        assert_eq!(settings.patterns.len(), 4);
        assert!(settings.covers("SerialComm"));
        assert!(!FixedBiosSettings::default().covers("BootMode"));
        assert!(FixedBiosSettings::default().is_empty());
    }

    #[test]
    fn covered_keys_names_only_the_fixed_keys_in_order() {
        let settings = BTreeMap::from([
            ("BootMode".to_string(), Value::from("Uefi")),
            ("IPv4HTTPSupport_009F".to_string(), Value::from("Enabled")),
            ("NumaNodesPerSocket".to_string(), Value::from(4)),
            (
                "Socket1Pcie6DisableOptionROM".to_string(),
                Value::from(true),
            ),
        ]);
        assert_eq!(
            fixed().covered_keys(&settings),
            [
                "BootMode",
                "IPv4HTTPSupport_009F",
                "Socket1Pcie6DisableOptionROM"
            ]
        );
        assert!(
            FixedBiosSettings::default()
                .covered_keys(&settings)
                .is_empty()
        );
    }
}
