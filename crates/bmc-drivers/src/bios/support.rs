/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! BIOS operations shared by the BIOS drivers.
//!
//! A driver reads [`RedfishResourcesExt::current_bios_settings`], works out
//! the settings it expects, then either [`compare`]s or stages those with
//! [`RedfishResourcesExt::stage_bios_attributes`].

use bmc_platform::{
    BiosAttributePattern, BiosDiff, BiosSettings, BiosStatus, DriverOutcome, FixedBiosSettings,
    OpCx, PlatformError,
};
use nv_redfish::core::{ActionError, Bmc};
use serde_json::Value;

use crate::bios::attributes::{BiosAttribute, desired_settings};
use crate::resources::{RedfishResourcesExt, attribute_map};

/// The settings `attributes` call for on a BIOS reporting `current`, with the
/// caller's `profile` for every attribute the driver does not reserve.
pub(super) fn expected(
    attributes: &[BiosAttribute],
    current: &BiosSettings,
    profile: &BiosSettings,
    reserved: &FixedBiosSettings,
) -> BiosSettings {
    with_profile(desired_settings(attributes, current), profile, reserved)
}

/// `settings` with every entry of the caller's `profile` for an attribute
/// `settings` does not already hold and the driver does not reserve.
pub(super) fn with_profile(
    mut settings: BiosSettings,
    profile: &BiosSettings,
    reserved: &FixedBiosSettings,
) -> BiosSettings {
    for (key, value) in &profile.attributes {
        if !reserved.covers(key) {
            settings
                .attributes
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
    settings
}

pub(super) fn exact(
    attributes: &[BiosAttribute],
) -> impl Iterator<Item = BiosAttributePattern> + '_ {
    attributes
        .iter()
        .map(|attribute| BiosAttributePattern::Exact(attribute.name))
}

/// Settings holding exactly `entries`.
pub(super) fn settings<const N: usize>(entries: [(&str, Value); N]) -> BiosSettings {
    BiosSettings {
        attributes: attribute_map(entries),
    }
}

/// Whether `current` holds `expected`, with every expected attribute whose
/// current value differs.
pub(super) fn compare(current: &BiosSettings, expected: &BiosSettings) -> BiosStatus {
    let differences: Vec<BiosDiff> = expected
        .attributes
        .iter()
        .filter_map(|(key, expected)| {
            let actual = current.attributes.get(key);
            (actual != Some(expected)).then(|| BiosDiff {
                key: key.clone(),
                expected: expected.clone(),
                actual: actual.cloned(),
            })
        })
        .collect();
    BiosStatus {
        is_applied: differences.is_empty(),
        differences,
    }
}

/// BIOS attribute checks and password mechanics shared by BIOS drivers.
pub(super) trait RedfishBiosExt<B: Bmc> {
    /// The attributes the BIOS currently runs with, for a BIOS that reports
    /// them to the BMC as the host starts: a BMC restarted since then serves
    /// no `Bios` link, or an empty `Bios` resource, which is
    /// [`PlatformError::NotReady`] until the host starts again.
    async fn reported_bios_settings(&self) -> Result<BiosSettings, PlatformError>;

    /// Whether the current BIOS holds `attribute`'s expected value; `None` when
    /// the BIOS does not report the attribute.
    async fn bios_attribute_holds(
        &self,
        attribute: BiosAttribute,
    ) -> Result<Option<bool>, PlatformError>;

    /// Changes the UEFI password named `password_name` through the advertised
    /// `Bios.ChangePassword` action; an empty `new_password` clears it.
    async fn change_bios_password(
        &self,
        password_name: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<DriverOutcome, PlatformError>
    where
        B::Error: ActionError;
}

impl<B: Bmc> RedfishBiosExt<B> for OpCx<'_, B> {
    async fn reported_bios_settings(&self) -> Result<BiosSettings, PlatformError> {
        let not_ready = || PlatformError::NotReady {
            message: "the BIOS has not reported its attributes since the BMC restarted; \
                      they return once the host starts again"
                .to_string(),
        };
        match self.current_bios_settings().await {
            Ok(current) if current.attributes.is_empty() => Err(not_ready()),
            Err(PlatformError::Unsupported) => Err(not_ready()),
            result => result,
        }
    }

    async fn bios_attribute_holds(
        &self,
        attribute: BiosAttribute,
    ) -> Result<Option<bool>, PlatformError> {
        Ok(self
            .current_bios_settings()
            .await?
            .attributes
            .get(attribute.name)
            .map(|value| attribute.value.matches(value)))
    }

    async fn change_bios_password(
        &self,
        password_name: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<DriverOutcome, PlatformError>
    where
        B::Error: ActionError,
    {
        self.bios()
            .await?
            .change_password(
                password_name.to_string(),
                Some(current_password.to_string()),
                new_password.to_string(),
            )
            .await
            .map(DriverOutcome::from)
            .map_err(|error| self.map_redfish_error(error))
    }
}

/// Asserts that `driver`'s apply of `profile`, on a BIOS already holding
/// `attributes`, `profile`, and the `idle` TPM attributes, stages exactly the
/// `staged` TPM clear request, and that status still reads as applied: the
/// request is one-shot and the BIOS resets it once performed.
#[cfg(test)]
pub(super) async fn assert_apply_requests_tpm_clear(
    driver: &dyn bmc_platform::Bios<bmc_mock::test_support::TestBmc>,
    attributes: &[BiosAttribute],
    profile: Value,
    idle: Value,
    staged: Value,
) {
    use std::collections::BTreeMap;

    use serde_json::json;

    use crate::test_support::{Fixture, body, path};

    const SYSTEM: &str = "/redfish/v1/Systems/1";
    const BIOS: &str = "/redfish/v1/Systems/1/Bios";
    const SETTINGS: &str = "/redfish/v1/Systems/1/Bios/SD";

    let profile = BiosSettings {
        attributes: serde_json::from_value(profile).expect("an object"),
    };
    let mut current = with_profile(
        desired_settings(attributes, &BiosSettings::default()),
        &profile,
        &FixedBiosSettings::default(),
    )
    .attributes;
    current.extend(serde_json::from_value::<BTreeMap<String, Value>>(idle).expect("an object"));
    let bmc = Fixture::new("Vendor", "", "1", "1")
        .document(
            SYSTEM,
            json!({"@odata.id": SYSTEM, "Id": "1", "Name": "System", "Bios": {"@odata.id": BIOS}}),
        )
        .document(
            BIOS,
            json!({
                "@odata.id": BIOS,
                "@Redfish.Settings": {"SettingsObject": {"@odata.id": SETTINGS}},
                "Id": "BIOS",
                "Name": "BIOS",
                "Attributes": current,
            }),
        )
        .document(
            SETTINGS,
            json!({"@odata.id": SETTINGS, "Id": "SD", "Name": "BIOS Settings", "Attributes": {}}),
        )
        .build()
        .await;
    let cx = bmc.cx().await;

    driver
        .apply(&cx, &profile, None)
        .await
        .expect("apply stages the settings");
    let writes = bmc.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(path(&writes[0]), SETTINGS);
    assert_eq!(body(&writes[0]), json!({ "Attributes": staged }));
    let status = driver
        .status(&cx, &profile, None)
        .await
        .expect("status reads");
    assert!(status.is_applied, "{status:?}");
}

#[cfg(test)]
mod tests {
    use bmc_mock::test_support::TestBmc;
    use bmc_platform::Bios;
    use serde_json::json;

    use super::*;
    use crate::bios::ami::ingrasys_vera_rubin::IngrasysVeraRubinBios;
    use crate::bios::ami::megarac::MegaRacBios;
    use crate::bios::dell::idrac::IdracBios;
    use crate::bios::giga_computing::ami::GigaComputingAmiBios;
    use crate::bios::hpe::ilo::IloBios;
    use crate::bios::liteon::power_shelf::LiteOnPowerShelfBios;
    use crate::bios::nvidia::bluefield::BlueFieldBios;
    use crate::bios::nvidia::bluefield4::BlueField4Bios;
    use crate::bios::nvidia::gbx00::Gbx00Bios;
    use crate::bios::nvidia::gh200::Gh200Bios;
    use crate::bios::nvidia::lpx::LpxBios;
    use crate::bios::nvidia::switch::SwitchBios;
    use crate::bios::nvidia::vera_rubin::VeraRubinBios;
    use crate::bios::nvidia::viking::VikingBios;
    use crate::bios::standard::StandardBios;
    use crate::bios::supermicro::smc::SmcBios;
    use crate::bios::{lenovo, supermicro};
    use crate::dell::idrac_with_job_service;
    use crate::test_support::{Fixture, assert_bios_writes_covered, body, path};

    fn host(current: Value) -> Fixture {
        Fixture::new("Vendor", "", "1", "1").bios("1", current, json!({}))
    }

    fn with_empty_boot_options(fixture: Fixture) -> Fixture {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        const BOOT_OPTIONS: &str = "/redfish/v1/Systems/1/BootOptions";
        fixture
            .document(
                SYSTEM,
                json!({"@odata.id": SYSTEM, "Id": "1", "Name": "1",
                       "Bios": {"@odata.id": format!("{SYSTEM}/Bios")},
                       "Boot": {"BootOptions": {"@odata.id": BOOT_OPTIONS}}}),
            )
            .document(
                BOOT_OPTIONS,
                json!({"@odata.id": BOOT_OPTIONS,
                       "@odata.type": "#BootOptionCollection.BootOptionCollection",
                       "Name": "Boot Options", "Members": []}),
            )
    }

    fn with_nvram_clear(fixture: Fixture) -> Fixture {
        const UPDATE_SERVICE: &str = "/redfish/v1/UpdateService";
        fixture.document(
            UPDATE_SERVICE,
            json!({
                "@odata.id": UPDATE_SERVICE,
                "Id": "UpdateService",
                "Name": "Update Service",
                "FirmwareInventory": {"@odata.id": "/redfish/v1/UpdateService/FirmwareInventory"},
                "Actions": {"Oem": {"#NvidiaUpdateService.ClearNVRAM": {
                    "target": "/redfish/v1/UpdateService/Actions/Oem/NvidiaUpdateService.ClearNVRAM"
                }}},
            }),
        )
    }

    #[tokio::test]
    async fn every_bios_write_is_a_reserved_attribute() {
        let option_roms = json!({
            "Socket0Pcie6DisableOptionROM": true,
            "Socket1Pcie6DisableOptionROM": true,
            "Unrelated": "x",
        });
        let cases: Vec<(&str, &dyn Bios<TestBmc>, Fixture)> = vec![
            ("AMI MegaRAC", &MegaRacBios, host(json!({"Unrelated": "x"}))),
            (
                "Dell iDRAC",
                &IdracBios,
                idrac_with_job_service("Disabled").bios(
                    "System.Embedded.1",
                    json!({
                        "RedirAfterBoot": "Disabled",
                        "ExtSerialConnector": "Serial2",
                        "BootSeqRetry": "Disabled",
                        "SerialPortAddress": "Com2",
                        "BootMode": "Bios",
                        "Unrelated": "x",
                    }),
                    json!({}),
                ),
            ),
            (
                "Giga Computing AMI",
                &GigaComputingAmiBios,
                host(json!({"Unrelated": "x"})),
            ),
            (
                "HPE iLO",
                &IloBios,
                host(json!({
                    "IntelProcVtd": "Disabled",
                    "ProcAmdIoVt": "Disabled",
                    "ProcVirtualization": "Disabled",
                    "Dhcpv4": "Disabled",
                    "HttpSupport": "Disabled",
                    "Unrelated": "x",
                })),
            ),
            (
                "Lenovo GB300",
                &lenovo::gb300::Gb300Bios,
                host(json!({"Unrelated": "x"})),
            ),
            (
                "Lenovo XCC",
                &lenovo::xcc::XccBios,
                with_empty_boot_options(host(json!({
                    "Processors_IntelVirtualizationTechnology": "Disabled",
                    "Processors_SVMMode": "Disabled",
                    "LegacyBIOS_NonOnboardPXE": "Enabled",
                    "LegacyBIOS_LegacyBIOS": "Enabled",
                    "Unrelated": "x",
                }))),
            ),
            (
                "BlueField with unspaced names",
                &BlueFieldBios,
                host(json!({"Unrelated": "x"})),
            ),
            (
                "BlueField with spaced names",
                &BlueFieldBios,
                host(json!({
                    "Host Privilege Level": "Privileged",
                    "Internal CPU Model": "Separated",
                    "Unrelated": "x",
                })),
            ),
            ("NVIDIA GBx00", &Gbx00Bios, host(option_roms.clone())),
            (
                "NVIDIA LP30",
                &LpxBios,
                host(
                    json!({"OpRomRpDisMask_low": 4294902015u32, "OpRomRpDisMask_high": 4294967295u32}),
                ),
            ),
            (
                "NVIDIA Vera Rubin",
                &VeraRubinBios,
                host(json!({"OpRomDisabledDevices": "0x15B31023 0x15B3A2DF", "Unrelated": "x"})),
            ),
            (
                "Ingrasys Vera Rubin",
                &IngrasysVeraRubinBios,
                host(json!({"TPMSecurityDeviceSupport": "Disabled", "Unrelated": "x"})),
            ),
            (
                "NVIDIA Viking",
                &VikingBios,
                with_nvram_clear(host(json!({
                    "SriovSupport": "Disabled",
                    "SRIOVEnable": "Disable",
                    "VTdSupport": "Disable",
                    "Ipv4Http": "Disabled",
                    "Ipv4Pxe": "Enabled",
                    "Ipv6Http": "Disabled",
                    "Ipv6Pxe": "Enabled",
                    "NvidiaInfiniteboot": "Disable",
                    "Unrelated": "x",
                }))),
            ),
            (
                "Supermicro GB300",
                &supermicro::gb300::Gb300Bios,
                host(option_roms),
            ),
            (
                "Supermicro SMC",
                &SmcBios,
                host(json!({
                    "QuietBoot_0001": true,
                    "CSMSupport_0002": "Enabled",
                    "SecureBootEnable_0003": true,
                    "TXTSupport_0004": "Disabled",
                    "DeviceSelect_0005": "TPM 1.2",
                    "IntelVTforDirectedI_O_VT_d_0006": "Disable",
                    "SR-IOVSupport_0007": "Disabled",
                    "SR_IOVSupport_0008": "Disabled",
                    "IPv4HTTPSupport_009F": "Disabled",
                    "IPv4PXESupport_000A": "Enabled",
                    "IPv6HTTPSupport_000B": "Enabled",
                    "IPv6PXESupport_000C": "Enabled",
                    "SecurityDeviceSupport_000D": "Disable",
                    "IntelVirtualizationTechnology_000E": "Disabled",
                    "PendingOperation_7A3C": "None",
                    "Re_tryBoot_000F": "Disabled",
                    "Unrelated": "x",
                })),
            ),
        ];
        for (scenario, driver, fixture) in cases {
            let bmc = fixture.build().await;
            let cx = bmc.cx().await;

            driver
                .apply(&cx, &BiosSettings::default(), None)
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));
            for (operation, result) in [
                ("TPM clear", driver.clear_tpm(&cx).await),
                ("reset", driver.reset(&cx).await),
                ("NVRAM clear", driver.clear_nvram(&cx).await),
                ("infinite boot", driver.enable_infinite_boot(&cx).await),
            ] {
                match result {
                    Ok(_) | Err(PlatformError::Unsupported) => {}
                    Err(error) => panic!("{scenario}: {operation}: {error}"),
                }
            }
            assert_bios_writes_covered(&bmc, &driver.reserved_bios_attributes(), scenario);
        }
    }

    /// Each platform with an infinite-boot setting stages that attribute
    /// alone; the others have none to stage.
    #[tokio::test]
    async fn infinite_boot_stages_the_platform_attribute_alone() {
        /// A driver, its BMC, and the attributes it stages, or `None` for
        /// `Unsupported`.
        type Row = (
            &'static str,
            &'static dyn Bios<TestBmc>,
            Fixture,
            Option<Value>,
        );
        let cases: Vec<Row> = vec![
            (
                "AMI MegaRAC",
                &MegaRacBios,
                host(json!({})),
                Some(json!({"EndlessBoot": "Enabled"})),
            ),
            (
                "Dell iDRAC",
                &IdracBios,
                idrac_with_job_service("Disabled").bios(
                    "System.Embedded.1",
                    json!({"BootSeqRetry": "Disabled"}),
                    json!({}),
                ),
                Some(json!({"BootSeqRetry": "Enabled"})),
            ),
            (
                "Giga Computing AMI",
                &GigaComputingAmiBios,
                host(json!({})),
                Some(json!({"GBT0183": "Enabled"})),
            ),
            (
                "Lenovo GB300",
                &lenovo::gb300::Gb300Bios,
                host(json!({})),
                Some(json!({"LEM0003": 50})),
            ),
            (
                "Lenovo XCC",
                &lenovo::xcc::XccBios,
                host(json!({})),
                Some(json!({"BootModes_InfiniteBootRetry": "Enabled"})),
            ),
            (
                "NVIDIA GBx00",
                &Gbx00Bios,
                host(json!({})),
                Some(json!({"EmbeddedUefiShell": "Disabled"})),
            ),
            (
                "NVIDIA Vera Rubin",
                &VeraRubinBios,
                host(json!({})),
                Some(json!({"EmbeddedUefiShell": "Disabled"})),
            ),
            (
                "Ingrasys Vera Rubin",
                &IngrasysVeraRubinBios,
                host(json!({})),
                Some(json!({"EmbeddedUefiShell": "Disabled"})),
            ),
            (
                "NVIDIA Viking",
                &VikingBios,
                host(json!({})),
                Some(json!({"NvidiaInfiniteboot": "Enable"})),
            ),
            ("HPE iLO", &IloBios, host(json!({})), None),
            ("standard Redfish", &StandardBios, host(json!({})), None),
        ];
        for (scenario, driver, fixture, expected) in cases {
            let bmc = fixture.build().await;
            let cx = bmc.cx().await;

            let result = driver.enable_infinite_boot(&cx).await;

            let staged: Vec<Value> = bmc
                .writes()
                .iter()
                .filter(|write| path(write).ends_with("/Bios/Settings"))
                .map(|write| body(write)["Attributes"].clone())
                .collect();
            match expected {
                Some(attributes) => {
                    result.unwrap_or_else(|error| panic!("{scenario}: {error}"));
                    assert_eq!(staged, [attributes], "{scenario}");
                }
                None => {
                    assert_eq!(result, Err(PlatformError::Unsupported), "{scenario}");
                    assert!(staged.is_empty(), "{scenario}: {staged:?}");
                }
            }
        }
    }

    #[test]
    fn drivers_writing_only_the_profile_fix_nothing() {
        let drivers: [&dyn Bios<TestBmc>; 5] = [
            &StandardBios,
            &LiteOnPowerShelfBios,
            &Gh200Bios,
            &BlueField4Bios,
            &SwitchBios,
        ];
        for driver in drivers {
            assert!(driver.reserved_bios_attributes().is_empty());
        }
    }

    fn from_json(attributes: serde_json::Value) -> BiosSettings {
        serde_json::from_value(json!({ "attributes": attributes })).expect("settings")
    }

    #[test]
    fn platform_expectations_and_reserved_attributes_win_over_the_profile() {
        let table = [BiosAttribute::string("Virtualization", "Enabled")];
        assert_eq!(
            expected(
                &table,
                &from_json(json!({"Virtualization": "Disabled", "Other": "x"})),
                &from_json(json!({
                    "Virtualization": "Profile",
                    "PowerProfile": "Performance",
                    "TpmOperation": "Clear",
                })),
                &FixedBiosSettings::new([BiosAttributePattern::Exact("TpmOperation")]),
            ),
            from_json(json!({
                "Virtualization": "Enabled",
                "PowerProfile": "Performance",
            }))
        );
    }
}
