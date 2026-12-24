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

//! Domain Profiles describe how an NVLink Domain is configured, independent
//! of the physical Rack inventory described by [`crate::rack_type::RackProfile`].

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::rack_type::{
    RackFirmwareObjectConfig, RackHardwareClass, RackHardwareTopology, RackHardwareType,
    RackProductFamily,
};

/// Fabric topology of an NVLink Domain.
///
/// The string form is the topology type RMS expects when configuring the
/// scale-up fabric manager, so it matches [`RackHardwareTopology`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DomainTopology {
    #[serde(rename = "gb200_nvl36r1_c2g4_topology")]
    Gb200Nvl36,
    #[serde(rename = "gb300_nvl36r1_c2g4_topology")]
    Gb300Nvl36,
    #[serde(rename = "gb200_nvl72r1_c2g4_topology")]
    Gb200Nvl72,
    #[serde(rename = "gb300_nvl72r1_c2g4_topology")]
    Gb300Nvl72,
    #[serde(rename = "vr_nvl8r1_c2g4_rtf_topology")]
    VrNvl8Rtf,
    #[serde(rename = "vr_nvl72r1_c2g4_topology")]
    VrNvl72,
}

impl DomainTopology {
    /// Topology in the form the existing component-manager fabric calls take.
    pub fn rms_topology(self) -> RackHardwareTopology {
        match self {
            Self::Gb200Nvl36 => RackHardwareTopology::Gb200Nvl36r1C2g4Topology,
            Self::Gb300Nvl36 => RackHardwareTopology::Gb300Nvl36r1C2g4Topology,
            Self::Gb200Nvl72 => RackHardwareTopology::Gb200Nvl72r1C2g4Topology,
            Self::Gb300Nvl72 => RackHardwareTopology::Gb300Nvl72r1C2g4Topology,
            Self::VrNvl8Rtf => RackHardwareTopology::VrNvl8r1C2g4RtfTopology,
            Self::VrNvl72 => RackHardwareTopology::VrNvl72r1C2g4Topology,
        }
    }
}

impl fmt::Display for DomainTopology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.rms_topology(), f)
    }
}

/// Expected membership for one kind of tray in a Domain.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainMemberRequirement {
    /// Number of trays of this kind a Domain with this profile contains.
    pub count: u32,

    /// Model name the trays are expected to report (e.g. "GB200").
    #[serde(default)]
    pub name: Option<String>,

    /// Vendor name the trays are expected to report (e.g. "NVIDIA").
    #[serde(default)]
    pub vendor: Option<String>,

    /// Optional custom attributes for trays of this kind.
    ///
    /// Missing maps default to empty. Keys and values are preserved exactly,
    /// with case-sensitive key matching. These attributes override the
    /// profile-level `attributes` with identical keys when a consumer combines
    /// both maps, as for Rack Profile roles.
    #[serde(default)]
    pub attributes: HashMap<String, String>,
}

/// Trays that make up a Domain. Unlike Rack capabilities, members are not tied
/// to a Rack or slot, so a Domain can be a subset of a Rack or span Racks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainMembers {
    pub compute: DomainMemberRequirement,
    pub switch: DomainMemberRequirement,
}

/// DomainProfile configures an NVLink Domain. It is referenced by
/// [`carbide_uuid::domain_profile::DomainProfileId`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainProfile {
    /// Fabric topology used when configuring the Domain.
    pub topology: DomainTopology,

    /// Number and kind of trays that make up the Domain. Counts are configured
    /// here and are not derived from `topology`.
    pub members: DomainMembers,

    /// Product family of the Domain members.
    #[serde(default)]
    pub product_family: Option<RackProductFamily>,

    /// Hardware type sent to RMS in firmware requests, as the Rack Profile's
    /// `rack_hardware_type` is. The rack firmware apply request uses `any`
    /// when it is unset or blank.
    #[serde(default)]
    pub hardware_type: Option<RackHardwareType>,

    /// Whether the Domain members are dev or production hardware. RMS
    /// firmware requests use it as the firmware type, as the Rack Profile's
    /// `rack_hardware_class` does. Unset is treated as production.
    #[serde(default)]
    pub hardware_class: Option<RackHardwareClass>,

    /// Optional custom attributes inherited by each member kind and sent in
    /// the RMS node descriptor.
    ///
    /// Missing maps default to empty. Keys and values are preserved exactly,
    /// with case-sensitive key matching. Member-level attributes override
    /// these with identical keys.
    #[serde(default)]
    pub attributes: HashMap<String, String>,

    /// Default firmware-object source for firmware operations on Domain members.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_object: Option<RackFirmwareObjectConfig>,
}

impl DomainProfile {
    /// Returns a copy that is safe to log or show to operators. Firmware URLs
    /// lose any credentials they carry.
    pub fn redacted(&self) -> Self {
        Self {
            firmware_object: self
                .firmware_object
                .as_ref()
                .map(RackFirmwareObjectConfig::redacted),
            ..self.clone()
        }
    }
}

/// DomainProfileConfig contains all known Domain Profiles, keyed by profile id.
///
/// The section is a transparent map rather than a flattened field. Figment
/// keeps the profile key in the path of an unknown-field error only for a map,
/// and the loader needs that key to apply the unknown-field policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DomainProfileConfig {
    pub domain_profiles: HashMap<String, DomainProfile>,
}

impl DomainProfileConfig {
    pub fn get(&self, name: &str) -> Option<&DomainProfile> {
        self.domain_profiles.get(name)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.domain_profiles.keys()
    }

    /// Rejects profiles that no Domain could satisfy.
    ///
    /// # Errors
    ///
    /// Returns a message naming the first profile with an empty id or a tray
    /// kind whose member count is zero.
    pub fn validate(&self) -> Result<(), String> {
        let mut ids: Vec<_> = self.domain_profiles.keys().collect();
        ids.sort();
        for id in ids {
            if id.is_empty() {
                return Err("domain profile id must not be empty".to_string());
            }
            let members = &self.domain_profiles[id].members;
            for (kind, requirement) in [("compute", &members.compute), ("switch", &members.switch)]
            {
                if requirement.count == 0 {
                    return Err(format!(
                        "domain profile '{id}' must require at least one {kind} tray"
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [(DomainTopology, RackHardwareTopology); 6] = [
        (
            DomainTopology::Gb200Nvl36,
            RackHardwareTopology::Gb200Nvl36r1C2g4Topology,
        ),
        (
            DomainTopology::Gb300Nvl36,
            RackHardwareTopology::Gb300Nvl36r1C2g4Topology,
        ),
        (
            DomainTopology::Gb200Nvl72,
            RackHardwareTopology::Gb200Nvl72r1C2g4Topology,
        ),
        (
            DomainTopology::Gb300Nvl72,
            RackHardwareTopology::Gb300Nvl72r1C2g4Topology,
        ),
        (
            DomainTopology::VrNvl8Rtf,
            RackHardwareTopology::VrNvl8r1C2g4RtfTopology,
        ),
        (
            DomainTopology::VrNvl72,
            RackHardwareTopology::VrNvl72r1C2g4Topology,
        ),
    ];

    /// The RMS wire value must not change when a topology moves to a Domain Profile.
    #[test]
    fn topology_config_and_wire_strings_match_rack_topology() {
        for (domain, rack) in ALL {
            let wire = rack.to_string();
            assert_eq!(domain.to_string(), wire, "{domain:?}");
            assert_eq!(domain.rms_topology(), rack, "{domain:?}");
            assert_eq!(
                serde_json::to_string(&domain).unwrap(),
                format!("\"{wire}\""),
                "{domain:?}"
            );
            assert_eq!(
                serde_json::from_str::<DomainTopology>(&format!("\"{wire}\"")).unwrap(),
                domain
            );
        }
    }

    #[test]
    fn domain_profile_config_toml() {
        let config: DomainProfileConfig = toml::from_str(
            r#"
[NVL72]
topology = "gb200_nvl72r1_c2g4_topology"
product_family = "gb200"

[NVL72.members.compute]
name = "GB200"
count = 18
vendor = "NVIDIA"

[NVL72.members.switch]
count = 9
"#,
        )
        .unwrap();

        let profile = config.get("NVL72").unwrap();
        assert_eq!(profile.topology, DomainTopology::Gb200Nvl72);
        assert_eq!(profile.product_family, Some(RackProductFamily::Gb200));
        assert_eq!(profile.firmware_object, None);
        assert_eq!(profile.members.compute.count, 18);
        assert_eq!(profile.members.compute.name.as_deref(), Some("GB200"));
        assert_eq!(profile.members.compute.vendor.as_deref(), Some("NVIDIA"));
        assert_eq!(profile.members.switch.count, 9);
        assert_eq!(profile.members.switch.name, None);
        assert!(config.get("missing").is_none());
        config.validate().unwrap();
    }

    #[test]
    fn domain_profile_requires_topology_and_rejects_unknown_fields() {
        for (scenario, input) in [
            (
                "missing topology",
                "[P.members.compute]\ncount = 1\n[P.members.switch]\ncount = 1\n",
            ),
            (
                "missing members",
                "[P]\ntopology = \"vr_nvl72r1_c2g4_topology\"\n",
            ),
            (
                "unknown topology",
                "[P]\ntopology = \"gb200_nvl72_topology\"\n[P.members.compute]\ncount = 1\n[P.members.switch]\ncount = 1\n",
            ),
            (
                "rack-only field",
                "[P]\ntopology = \"vr_nvl72r1_c2g4_topology\"\nrack_capabilities = 1\n[P.members.compute]\ncount = 1\n[P.members.switch]\ncount = 1\n",
            ),
        ] {
            assert!(
                toml::from_str::<DomainProfileConfig>(input).is_err(),
                "{scenario}"
            );
        }
    }

    #[test]
    fn validate_rejects_empty_member_counts() {
        let profile = |compute: u32, switch: u32| DomainProfile {
            topology: DomainTopology::VrNvl72,
            members: DomainMembers {
                compute: DomainMemberRequirement {
                    count: compute,
                    ..Default::default()
                },
                switch: DomainMemberRequirement {
                    count: switch,
                    ..Default::default()
                },
            },
            product_family: None,
            hardware_type: None,
            hardware_class: None,
            attributes: HashMap::new(),
            firmware_object: None,
        };
        for (scenario, id, compute, switch, expect) in [
            ("valid", "P", 18, 9, None),
            (
                "no compute",
                "P",
                0,
                9,
                Some("domain profile 'P' must require at least one compute tray"),
            ),
            (
                "no switch",
                "P",
                18,
                0,
                Some("domain profile 'P' must require at least one switch tray"),
            ),
            (
                "empty id",
                "",
                18,
                9,
                Some("domain profile id must not be empty"),
            ),
        ] {
            let config = DomainProfileConfig {
                domain_profiles: HashMap::from([(id.to_string(), profile(compute, switch))]),
            };
            assert_eq!(config.validate().err().as_deref(), expect, "{scenario}");
        }
    }

    #[test]
    fn loads_rms_request_fields_like_a_rack_profile() {
        let profile: DomainProfile = toml::from_str(
            r#"
topology = "gb200_nvl36r1_c2g4_topology"
hardware_type = "dsx_gb200nvl_36x1"
hardware_class = "dev"
attributes = { site = "profile", tier = "profile" }
[members.compute]
count = 9
attributes = { tier = "compute" }
[members.switch]
count = 9
"#,
        )
        .unwrap();

        assert_eq!(
            profile.hardware_type.as_ref().unwrap().0,
            "dsx_gb200nvl_36x1"
        );
        assert_eq!(profile.hardware_class, Some(RackHardwareClass::Dev));
        assert_eq!(profile.attributes["tier"], "profile");
        assert_eq!(profile.members.compute.attributes["tier"], "compute");
        assert!(profile.members.switch.attributes.is_empty());

        let bare: DomainProfile = toml::from_str(
            "topology = \"gb200_nvl36r1_c2g4_topology\"\n[members.compute]\ncount = 1\n[members.switch]\ncount = 1\n",
        )
        .unwrap();
        assert_eq!(bare.hardware_type, None);
        assert_eq!(bare.hardware_class, None);
        assert!(bare.attributes.is_empty());
    }

    #[test]
    fn redacted_strips_firmware_url_credentials_and_keeps_the_rest() {
        let profile: DomainProfile = toml::from_str(
            r#"
topology = "gb200_nvl72r1_c2g4_topology"
[members.compute]
count = 18
[members.switch]
count = 9
[firmware_object]
url = "https://user:private-password@example.com/sot.json?private-token#private-fragment"
access_token_credential = "firmware-token"
fetch_timeout = "45s"
"#,
        )
        .unwrap();

        let redacted = profile.redacted();
        let firmware = redacted.firmware_object.as_ref().unwrap();
        assert_eq!(firmware.url.as_str(), "https://example.com/sot.json");
        assert!(!format!("{redacted:?}").contains("private-"));
        // Everything except the URL is retained, and the source is untouched.
        let original = profile.firmware_object.as_ref().unwrap();
        assert_eq!(
            firmware.access_token_credential,
            original.access_token_credential
        );
        assert_eq!(firmware.fetch_timeout, original.fetch_timeout);
        assert_eq!(redacted.members, profile.members);
        assert!(original.url.as_str().contains("private-password"));
    }

    #[test]
    fn redacted_replaces_a_url_without_an_authority() {
        // Without a host, "user:password" parses as a scheme and path.
        let firmware: RackFirmwareObjectConfig =
            toml::from_str(r#"url = "user:private-password""#).unwrap();

        let redacted = firmware.redacted();
        assert_eq!(redacted.url.as_str(), "about:invalid-firmware-url");
        assert!(!format!("{redacted:?}").contains("private-"));
    }
}
