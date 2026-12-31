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

use std::collections::HashMap;

use carbide_test_support::value_scenarios;
use model::firmware::{Firmware, FirmwareComponentType, FirmwareVersionFormat, HostFirmwareConfig};

use crate::config::*;

#[test]
fn bluefield_bmc_reports_resolve_existing_firmware_profiles() {
    use bmc_vendor::BMCVendor;
    use model::site_explorer::{Chassis, ComputerSystem, EndpointExplorationReport};

    let profiles = |names: &[&str]| {
        names
            .iter()
            .map(|&model| {
                (
                    model.to_owned(),
                    Firmware {
                        vendor: BMCVendor::Nvidia,
                        model: model.to_owned(),
                        ..Default::default()
                    },
                )
            })
            .collect()
    };
    let snapshot = FirmwareConfig::new(
        Default::default(),
        &profiles(&["B4240", "B4240V"]),
        &profiles(&[
            "Bluefield 2 SmartNIC Main Card",
            "Bluefield 3 SmartNIC Main Card",
        ]),
        Default::default(),
    )
    .create_snapshot();
    for (system_model, card_model, expected_profile) in [
        (
            None,
            "NVIDIA BlueField 2 DPU",
            "Bluefield 2 SmartNIC Main Card",
        ),
        (None, "BlueField-3 DPU", "Bluefield 3 SmartNIC Main Card"),
        (Some("B4240"), "B4240", "B4240"),
        (Some("B4240V"), "B4240V", "B4240V"),
    ] {
        let report = EndpointExplorationReport {
            vendor: Some(BMCVendor::Nvidia),
            systems: vec![ComputerSystem {
                id: "Bluefield".into(),
                model: system_model.map(str::to_owned),
                ..Default::default()
            }],
            chassis: vec![Chassis {
                id: "Card1".into(),
                model: Some(card_model.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let selected = snapshot.find_fw_info_for_host_report(&report);
        assert_eq!(
            selected.as_ref().map(|fw| fw.model.as_str()),
            Some(expected_profile)
        );
    }

    let report = EndpointExplorationReport {
        vendor: Some(BMCVendor::Nvidia),
        systems: vec![ComputerSystem {
            id: "Bluefield".into(),
            ..Default::default()
        }],
        chassis: vec![Chassis {
            id: "Bluefield_BMC".into(),
            model: Some("Nvidia-BMCMezz".into()),
            part_number: Some("900-9D3B6-00CV-AA0".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let selected = snapshot.find_fw_info_for_host_report(&report);
    assert_eq!(
        selected.as_ref().map(|fw| fw.model.as_str()),
        Some("Bluefield 3 SmartNIC Main Card")
    );
}

#[test]
fn bluefield_bmc_rules_override_and_removal_recompute_persisted_dpu_models() {
    use bmc_vendor::BMCVendor;
    use model::site_explorer::{BlueFieldBmcRules, ComputerSystem, EndpointExplorationReport};

    let profiles = [
        "Bluefield 2 SmartNIC Main Card",
        "Bluefield 3 SmartNIC Main Card",
    ]
    .into_iter()
    .map(|name| {
        (
            name.to_owned(),
            Firmware {
                vendor: BMCVendor::Nvidia,
                model: name.into(),
                ..Default::default()
            },
        )
    })
    .collect();
    let config = |generation: Option<&str>| {
        let rules: BlueFieldBmcRules = generation.map(|generation| serde_json::from_value(serde_json::json!([{
            "id": "site-card", "generation": generation,
            "conditions": [{"sources": ["system_part_number"], "patterns": [{"prefix": "900-9D3B6"}]}]
        }])).unwrap()).unwrap_or_default();
        FirmwareConfig::new(Default::default(), &HashMap::new(), &profiles, rules)
    };
    let mut report = EndpointExplorationReport {
        vendor: Some(BMCVendor::Nvidia),
        model: Some("bluefield3".into()),
        systems: vec![ComputerSystem {
            id: "Bluefield".into(),
            part_number: Some("900-9D3B6-00CV-AA0".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        config(None)
            .create_snapshot()
            .find(BMCVendor::Nvidia, "unknown")
            .is_none()
    );
    for (generation, expected) in [
        (Some("unknown"), None),
        (Some("bluefield2"), Some("Bluefield 2 SmartNIC Main Card")),
    ] {
        let config = config(generation);
        assert_eq!(config.model_for_report(&report).as_deref(), generation);
        let snapshot = config.create_snapshot_with_overrides([]);
        assert_eq!(snapshot.bluefield_bmc_rules(), config.bluefield_bmc_rules());
        assert_eq!(
            snapshot
                .find_fw_info_for_host_report(&report)
                .map(|fw| fw.model),
            expected.map(str::to_owned)
        );
    }
    // A persisted site inference must not outlive removal of the site rules.
    report.model = Some("bluefield2".into());
    assert_eq!(
        config(None)
            .create_snapshot()
            .find_fw_info_for_host_report(&report)
            .unwrap()
            .model,
        "Bluefield 3 SmartNIC Main Card"
    );
    // Explicit Redfish facts retain priority over inferred generation and cache.
    report.systems[0].model = Some("N/A".into());
    assert!(
        config(Some("bluefield2"))
            .create_snapshot()
            .find_fw_info_for_host_report(&report)
            .is_none()
    );
    report.systems[0].model = Some("Bluefield 3 SmartNIC Main Card".into());
    assert_eq!(
        config(Some("unknown"))
            .create_snapshot()
            .find_fw_info_for_host_report(&report)
            .unwrap()
            .model,
        "Bluefield 3 SmartNIC Main Card"
    );
    // Non-DPU reports keep the existing persisted-model lookup behavior.
    report.systems[0].id = "System".into();
    report.model = Some("bluefield2".into());
    assert_eq!(
        config(None)
            .create_snapshot()
            .find_fw_info_for_host_report(&report)
            .unwrap()
            .model,
        "Bluefield 2 SmartNIC Main Card"
    );
}

const LENOVO_CFG: &str = r#"
model = "ThinkSystem HS350X V3"
vendor = "Lenovo"

[components.bmc]
current_version_reported_as = "BMCImage1"
preingest_upgrade_when_below = "1.27.260418"

[[components.bmc.known_firmware]]
version = "1.27.260418"
filename = "/opt/carbide/firmware/lenovo-thinksystem_hs350x_v3-bmc-1.27.260418/lnvgy_fw_BMC_igc602j-1.27_anyos_noarch.ima"
default = true
"#;

/// Host default lookup reaches these diagnostics from a public passive read.
/// Keep useful lookup/parse categories without dumping signed artifact URLs or
/// the source snippets included in TOML parser errors.
#[test]
fn catalog_diagnostics_exclude_artifacts_and_invalid_source() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let invalid = directory.path().join("invalid");
    std::fs::create_dir(&invalid)?;
    let invalid_source = "version = [private-parser-source";
    let parse_error = toml::from_str::<Firmware>(invalid_source).expect_err("malformed metadata");
    let expected_span = parse_error
        .span()
        .expect("TOML parser exposes the invalid byte range");
    std::fs::write(invalid.join("metadata.toml"), invalid_source)?;
    let mut config = FirmwareConfig::new(
        directory.path().into(),
        &HashMap::new(),
        &HashMap::new(),
        Default::default(),
    );
    config.add_test_override(
        LENOVO_CFG
            .replace("filename =", "url =")
            .replace("/opt/carbide/firmware/", "https://private-artifact-token/"),
    );

    let logs = carbide_instrument::testing::capture_logs(|| {
        assert!(
            config
                .create_snapshot()
                .find(bmc_vendor::BMCVendor::Lenovo, "ThinkSystem HS350X V3")
                .is_some()
        );
    });

    assert!(logs.iter().any(|log| log.field("found") == Some("true")));
    let parse_log = logs
        .iter()
        .find(|log| log.field("error_category") == Some("invalid_metadata"))
        .expect("invalid metadata retains its diagnostic category");
    assert_eq!(
        parse_log.field("error_byte_start"),
        Some(expected_span.start.to_string().as_str())
    );
    assert_eq!(
        parse_log.field("error_byte_end"),
        Some(expected_span.end.to_string().as_str())
    );
    assert_eq!(parse_log.field("error"), None);
    for marker in ["private-artifact-token", "private-parser-source"] {
        assert!(
            logs.iter().all(|log| !format!("{log:?}").contains(marker)),
            "{marker}"
        );
    }
    Ok(())
}

const LENOVOAMI_CFG: &str = r#"
model = "ThinkSystem HS350X V3"
vendor = "LenovoAMI"

[components.bmc]
current_version_reported_as = "BMCImage1"

[[components.bmc.known_firmware]]
version = "1.28.260500"
filename = "/opt/carbide/firmware/lenovoami-thinksystem_hs350x_v3-bmc-1.28.260500/lnvgy_fw_BMC_igc602x-1.28_anyos_noarch.ima"
default = true
"#;

const LENOVO_RUNTIME_CFG: &str = r#"
model = "ThinkSystem HS350X V3"
vendor = "Lenovo"

[components.bmc]
current_version_reported_as = "BMCImage1"

[[components.bmc.known_firmware]]
version = "1.29.260700"
filename = "/opt/carbide/firmware/lenovo-thinksystem_hs350x_v3-bmc-1.29.260700/lnvgy_fw_BMC_igc602z-1.29_anyos_noarch.ima"
default = true
"#;

const DELL_METADATA_CFG: &str = r#"
model = "PowerEdge R750"
vendor = "Dell"
ordering = ["uefi", "bmc"]
explicit_start_needed = true

[components.uefi]
current_version_reported_as = "^Installed-.*__BIOS.Setup."
preingest_upgrade_when_below = "1.13.2"

[[components.uefi.known_firmware]]
version = "1.13.2"
filename = "/opt/carbide/firmware/dell-poweredge_r750-uefi-1.13.2/BIOS_T3H20_WN64_1.13.2.EXE"
default = true

[components.bmc]
current_version_reported_as = "^Installed-.*__iDRAC."
preingest_upgrade_when_below = "7.10.30.00"

[[components.bmc.known_firmware]]
version = "7.10.30.00"
filename = "/opt/carbide/firmware/dell-poweredge_r750-bmc-7.10.30.00/iDRAC.EXE"
default = true
"#;

const DELL_RUNTIME_CFG: &str = r#"
model = "PowerEdge R750"
vendor = "Dell"
ordering = ["cx7", "bmc"]
explicit_start_needed = false

[components.bmc]
current_version_reported_as = "^Runtime-BMC$"
preingest_upgrade_when_below = "7.20.00.00"

[[components.bmc.known_firmware]]
version = "7.10.30.00"
url = "https://firmware.example.invalid/bmc-7.10.30.00-runtime.exe"
default = false

[[components.bmc.known_firmware]]
version = "7.20.00.00"
url = "https://firmware.example.invalid/bmc-7.20.00.00.exe"
default = true

[components.cx7]
current_version_reported_as = "^CX7_[0-9]+$"

[[components.cx7.known_firmware]]
version = "28.48.1000"
url = "https://firmware.example.invalid/cx7-28.48.1000.bin"
default = true
"#;

#[derive(Clone, Copy, Debug)]
enum LenovoLookupCase {
    DirectLenovo,
    LenovoAmiFallback,
    LenovoAmiOverride,
    MissingVendor,
}

#[derive(Debug, PartialEq)]
struct FirmwareLookupSummary {
    vendor: String,
    bmc_version: Option<String>,
}

fn config_with_overrides(overrides: &[&str]) -> FirmwareConfig {
    let mut config: FirmwareConfig = Default::default();
    for ovrd in overrides {
        config.add_test_override((*ovrd).to_string());
    }
    config
}

fn summarize_firmware(firmware: Firmware) -> FirmwareLookupSummary {
    FirmwareLookupSummary {
        vendor: firmware.vendor.to_string(),
        bmc_version: firmware
            .components
            .get(&FirmwareComponentType::Bmc)
            .and_then(|component| {
                component
                    .known_firmware
                    .iter()
                    .find(|firmware| firmware.default)
                    .or_else(|| component.known_firmware.first())
            })
            .map(|firmware| firmware.version.clone()),
    }
}

fn summarize_lenovo_lookup(case: LenovoLookupCase) -> Option<FirmwareLookupSummary> {
    let (overrides, vendor) = match case {
        LenovoLookupCase::DirectLenovo => (&[LENOVO_CFG][..], bmc_vendor::BMCVendor::Lenovo),
        LenovoLookupCase::LenovoAmiFallback => {
            (&[LENOVO_CFG][..], bmc_vendor::BMCVendor::LenovoAMI)
        }
        // The lookup summaries here intentionally ignore upgrade thresholds; this
        // case only checks that a vendor-specific LenovoAMI config wins.
        LenovoLookupCase::LenovoAmiOverride => (
            &[LENOVO_CFG, LENOVOAMI_CFG][..],
            bmc_vendor::BMCVendor::LenovoAMI,
        ),
        LenovoLookupCase::MissingVendor => (&[LENOVO_CFG][..], bmc_vendor::BMCVendor::Dell),
    };
    config_with_overrides(overrides)
        .create_snapshot()
        .find(vendor, "ThinkSystem HS350X V3")
        .map(summarize_firmware)
}

#[test]
fn merging_config_keeps_version_format_unless_newer_entry_sets_it() {
    let gpu = |extra: &str| {
        format!(
            r#"
vendor = "Lenovo"
model = "ThinkSystem SR680a V4"

[components.gpu]
current_version_reported_as = "^ExpBoard_1$"
{extra}
"#
        )
    };
    let mut config: FirmwareConfig = Default::default();
    config.add_test_override(gpu(r#"version_format = "vbios""#));
    config.add_test_override(gpu(r#"preingest_upgrade_when_below = "97.10.7E.00.03""#));

    let snapshot = config.create_snapshot();
    let component =
        &snapshot.data["lenovo:thinksystem sr680a v4"].components[&FirmwareComponentType::Gpu];
    assert_eq!(component.version_format, Some(FirmwareVersionFormat::Vbios));
    assert_eq!(
        component.preingest_upgrade_when_below.as_deref(),
        Some("97.10.7E.00.03")
    );
}

#[test]
fn merging_config_skips_entry_whose_minimum_breaks_version_format() {
    let gpu = |extra: &str| {
        format!(
            r#"
vendor = "Lenovo"
model = "ThinkSystem SR680a V4"

[components.gpu]
current_version_reported_as = "^ExpBoard_1$"
{extra}
"#
        )
    };
    // Each case is (older entry, newer entry, kept format, kept minimum). The
    // newer entry is skipped because the merged component is malformed.
    let cases = [
        (
            "version_format = \"vbios\"\npreingest_upgrade_when_below = \"97.10.7E.00.03\"",
            "version_format = \"vbios\"\npreingest_upgrade_when_below = \"97.10.7E.00.3\"",
            Some(FirmwareVersionFormat::Vbios),
            "97.10.7E.00.03",
        ),
        // The format and the minimum come from different entries.
        (
            r#"preingest_upgrade_when_below = "1.13.2""#,
            r#"version_format = "vbios""#,
            None,
            "1.13.2",
        ),
    ];
    for (older, newer, version_format, minimum) in cases {
        let mut config: FirmwareConfig = Default::default();
        config.add_test_override(gpu(older));
        config.add_test_override(gpu(newer));

        let snapshot = config.create_snapshot();
        let component =
            &snapshot.data["lenovo:thinksystem sr680a v4"].components[&FirmwareComponentType::Gpu];
        assert_eq!(component.version_format, version_format);
        assert_eq!(
            component.preingest_upgrade_when_below.as_deref(),
            Some(minimum)
        );
    }
}

#[test]
fn merging_config() -> eyre::Result<()> {
    let cfg1 = r#"
    vendor = "Dell"
    model = "PowerEdge R750"
    ordering = ["uefi", "bmc"]


    [components.uefi]
    current_version_reported_as = "^Installed-.*__BIOS.Setup."
    preingest_upgrade_when_below = "1.13.2"

    [[components.uefi.known_firmware]]
    version = "1.13.2"
    url = "https://artifactory.nvidia.com/artifactory/sw-ngc-forge-cargo-local/misc/BIOS_T3H20_WN64_1.13.2.EXE"
    default = true
"#;
    let cfg2 = r#"
model = "PowerEdge R750"
vendor = "Dell"

[components.uefi]
current_version_reported_as = "^Installed-.*__BIOS.Setup."
preingest_upgrade_when_below = "1.13.3"

[[components.uefi.known_firmware]]
version = "1.13.3"
url = "https://artifactory.nvidia.com/artifactory/sw-ngc-forge-cargo-local/misc/BIOS_T3H20_WN64_1.13.2.EXE"
default = true

[components.bmc]
current_version_reported_as = "^Installed-.*__iDRAC."

[[components.bmc.known_firmware]]
version = "7.10.30.00"
filenames = ["/opt/carbide/iDRAC-with-Lifecycle-Controller_Firmware_HV310_WN64_7.10.30.00_A00.EXE", "/opt/carbide/iDRAC-with-Lifecycle-Controller_Firmware_HV310_WN64_7.10.30.00_A01.EXE"]
default = true
    "#;
    let mut config: FirmwareConfig = Default::default();
    config.add_test_override(cfg1.to_string());
    config.add_test_override(cfg2.to_string());

    println!("{config:#?}");
    let snapshot = config.create_snapshot();
    let server = snapshot.data.get("dell:poweredge r750").unwrap();
    assert_eq!(
        server
            .components
            .get(&FirmwareComponentType::Uefi)
            .unwrap()
            .known_firmware
            .len(),
        2
    );
    assert_eq!(
        server
            .components
            .get(&FirmwareComponentType::Bmc)
            .unwrap()
            .known_firmware
            .len(),
        1
    );
    assert_eq!(
        server
            .components
            .get(&FirmwareComponentType::Bmc)
            .unwrap()
            .known_firmware
            .first()
            .unwrap()
            .filenames
            .len(),
        2
    );
    assert_eq!(
        *server
            .components
            .get(&FirmwareComponentType::Uefi)
            .unwrap()
            .preingest_upgrade_when_below
            .as_ref()
            .unwrap(),
        "1.13.3".to_string()
    );
    Ok(())
}

#[test]
fn finds_lenovo_firmware_configs() {
    value_scenarios!(
        summarize_lenovo_lookup:
        "direct lookup" {
            LenovoLookupCase::DirectLenovo => Some(FirmwareLookupSummary {
                vendor: "lenovo".to_string(),
                bmc_version: Some("1.27.260418".to_string()),
            }),
        }

        "lenovoami fallback" {
            LenovoLookupCase::LenovoAmiFallback => Some(FirmwareLookupSummary {
                vendor: "lenovo".to_string(),
                bmc_version: Some("1.27.260418".to_string()),
            }),
        }

        "lenovoami override" {
            LenovoLookupCase::LenovoAmiOverride => Some(FirmwareLookupSummary {
                vendor: "lenovoami".to_string(),
                bmc_version: Some("1.28.260500".to_string()),
            }),
        }

        "unmatched vendor" {
            LenovoLookupCase::MissingVendor => None,
        }
    );
}

#[test]
fn create_snapshot_with_overrides_uses_runtime_default_for_matching_component() -> eyre::Result<()>
{
    let runtime_config = toml::from_str::<HostFirmwareConfig>(LENOVO_RUNTIME_CFG)?;

    let snapshot =
        config_with_overrides(&[LENOVO_CFG]).create_snapshot_with_overrides([runtime_config]);

    assert_eq!(
        snapshot
            .find(bmc_vendor::BMCVendor::Lenovo, "ThinkSystem HS350X V3")
            .map(summarize_firmware),
        Some(FirmwareLookupSummary {
            vendor: "lenovo".to_string(),
            bmc_version: Some("1.29.260700".to_string()),
        })
    );
    Ok(())
}

#[test]
fn create_snapshot_with_overrides_merges_runtime_config_with_metadata() -> eyre::Result<()> {
    let runtime_config = toml::from_str::<HostFirmwareConfig>(DELL_RUNTIME_CFG)?;

    let snapshot = config_with_overrides(&[DELL_METADATA_CFG])
        .create_snapshot_with_overrides([runtime_config]);
    let server = snapshot.data.get("dell:poweredge r750").unwrap();

    assert!(!server.explicit_start_needed);
    assert_eq!(
        server.ordering,
        vec![
            FirmwareComponentType::Uefi,
            FirmwareComponentType::Bmc,
            FirmwareComponentType::Cx7
        ]
    );

    let uefi = server.components.get(&FirmwareComponentType::Uefi).unwrap();
    assert_eq!(
        uefi.known_firmware
            .iter()
            .filter(|firmware| firmware.default)
            .map(|firmware| firmware.version.as_str())
            .collect::<Vec<_>>(),
        vec!["1.13.2"]
    );

    let bmc = server.components.get(&FirmwareComponentType::Bmc).unwrap();
    assert_eq!(
        bmc.current_version_reported_as
            .as_ref()
            .map(|regex| regex.as_str()),
        Some("^Runtime-BMC$")
    );
    assert_eq!(
        bmc.preingest_upgrade_when_below.as_deref(),
        Some("7.20.00.00")
    );
    assert_eq!(
        bmc.known_firmware
            .iter()
            .map(|firmware| {
                (
                    firmware.version.as_str(),
                    firmware.default,
                    firmware.filename.as_deref(),
                    firmware.url.as_deref(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (
                "7.10.30.00",
                false,
                None,
                Some("https://firmware.example.invalid/bmc-7.10.30.00-runtime.exe")
            ),
            (
                "7.20.00.00",
                true,
                None,
                Some("https://firmware.example.invalid/bmc-7.20.00.00.exe")
            ),
        ]
    );

    let cx7 = server.components.get(&FirmwareComponentType::Cx7).unwrap();
    assert_eq!(cx7.known_firmware[0].version, "28.48.1000");

    Ok(())
}

#[test]
fn create_snapshot_with_overrides_preserves_metadata_explicit_start_when_runtime_omits()
-> eyre::Result<()> {
    let mut runtime_config = toml::from_str::<HostFirmwareConfig>(DELL_RUNTIME_CFG)?;
    runtime_config.explicit_start_needed = None;

    let snapshot = config_with_overrides(&[DELL_METADATA_CFG])
        .create_snapshot_with_overrides([runtime_config]);
    let server = snapshot.data.get("dell:poweredge r750").unwrap();

    assert!(server.explicit_start_needed);

    Ok(())
}

#[test]
fn cx7_component_config_parses_as_first_class_component() -> eyre::Result<()> {
    let cfg = r#"
model = "DGXH100"
vendor = "Nvidia"
ordering = ["hgxbmc", "combinedbmcuefi", "uefi", "bmc", "cx7"]

[components.cx7]
current_version_reported_as = "^CX7_[0-9]+$"

[[components.cx7.known_firmware]]
version = "28.47.2682"
filename = "/opt/carbide/firmware/nvidia-dgxh100-cx7-28.47.2682/cx7.bin"
filenames = ["/opt/carbide/firmware/nvidia-dgxh100-cx7-28.47.2682/cx7.bin"]
default = true
power_drains_needed = 1

[[components.cx7.known_firmware.files]]
filename = "/opt/carbide/firmware/nvidia-dgxh100-cx7-28.47.2682/cx7.bin"
sha256 = "abc123"

[[components.cx7.known_firmware.files]]
url = "https://firmware.example.invalid/cx7.bin"
sha256 = "def456"

[components.cx7.known_firmware.scout]
execution_timeout_seconds = 1800
artifact_download_timeout_seconds = 600
"#;
    let mut config: FirmwareConfig = Default::default();
    config.add_test_override(cfg.to_string());

    let snapshot = config.create_snapshot();
    let server = snapshot.data.get("nvidia:dgxh100").unwrap();
    assert_eq!(
        server.ordering.last().copied(),
        Some(FirmwareComponentType::Cx7)
    );

    let cx7 = server.components.get(&FirmwareComponentType::Cx7).unwrap();
    assert!(cx7.current_version_reported_as.is_some());
    let firmware = cx7.known_firmware.first().unwrap();
    assert_eq!(firmware.version, "28.47.2682");
    assert_eq!(firmware.power_drains_needed, Some(1));
    assert_eq!(firmware.files.len(), 2);
    assert_eq!(
        firmware.files[0].filename.as_deref(),
        Some("/opt/carbide/firmware/nvidia-dgxh100-cx7-28.47.2682/cx7.bin")
    );
    assert_eq!(firmware.files[1].filename, None);
    assert_eq!(
        firmware.files[1].url.as_deref(),
        Some("https://firmware.example.invalid/cx7.bin")
    );

    let scout = firmware.scout.as_ref().unwrap();
    assert_eq!(scout.execution_timeout_seconds, 1800);
    assert_eq!(scout.artifact_download_timeout_seconds, 600);
    assert!(scout.script.is_none());
    Ok(())
}
