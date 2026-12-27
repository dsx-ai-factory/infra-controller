/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    Bios, BiosSettings, BiosStatus, BootInterfaceSelector, DriverOutcome, FixedBiosSettings, OpCx,
    PlatformError,
};
use nv_redfish::core::{ActionError, Bmc};

use crate::bios::attributes::BiosAttribute;
use crate::bios::standard::StandardBios;
use crate::bios::support::{RedfishBiosExt as _, compare, exact, expected};
use crate::resources::RedfishResourcesExt as _;

/// Ingrasys Vera Rubin NVL compute trays: an AMI BIOS that reports GPU
/// exposure as an enumeration and takes the standard `AdministratorPassword`
/// UEFI password name.
pub(crate) struct IngrasysVeraRubinBios;

const ATTRIBUTES: &[BiosAttribute] = &[
    // The attribute registry lists it, but BIOS Q31IG_06.07.01.08_03A0 does
    // not report it among the current attributes.
    BiosAttribute::string("TPMSecurityDeviceSupport", "Enabled"),
    INFINITE_BOOT,
    BiosAttribute::string("GpuExposeAsPcie", "Enabled").required(),
];

/// Disabling the embedded UEFI shell keeps the BIOS retrying boot instead of
/// dropping into the shell.
const INFINITE_BOOT: BiosAttribute =
    BiosAttribute::string("EmbeddedUefiShell", "Disabled").required();

fn reserved() -> FixedBiosSettings {
    FixedBiosSettings::new(exact(ATTRIBUTES))
}

#[async_trait]
impl<B: Bmc> Bios<B> for IngrasysVeraRubinBios
where
    B::Error: ActionError,
{
    fn standard(&self) -> &dyn Bios<B> {
        &StandardBios
    }

    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        reserved()
    }

    async fn apply(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        _boot_interface: Option<&BootInterfaceSelector>,
    ) -> Result<DriverOutcome, PlatformError> {
        let current = cx.current_bios_settings().await?;
        cx.stage_bios_attributes(&expected(ATTRIBUTES, &current, profile, &reserved()).attributes)
            .await
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        _boot_interface: Option<&BootInterfaceSelector>,
    ) -> Result<BiosStatus, PlatformError> {
        let current = cx.current_bios_settings().await?;
        Ok(compare(
            &current,
            &expected(ATTRIBUTES, &current, profile, &reserved()),
        ))
    }

    async fn infinite_boot_enabled(&self, cx: &OpCx<'_, B>) -> Result<Option<bool>, PlatformError> {
        cx.bios_attribute_holds(INFINITE_BOOT).await
    }

    async fn enable_infinite_boot(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        cx.stage_bios_attributes(&INFINITE_BOOT.to_map()).await
    }
}

#[cfg(test)]
mod tests {
    use bmc_platform::BiosDiff;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::Fixture;

    /// Settings as the 03A0 BIOS reports them: GPU exposure as an enumeration
    /// and no TPM attribute.
    fn reported(overrides: Value) -> Value {
        let mut attributes = json!({
            "EmbeddedUefiShell": "Disabled",
            "GpuExposeAsPcie": "Enabled",
            "SecureBoot": "Enabled",
        });
        attributes
            .as_object_mut()
            .expect("an object")
            .extend(overrides.as_object().expect("an object").clone());
        attributes
    }

    /// Status holds on the attributes 03A0 reports and names each one that
    /// differs; a TPM setting the BIOS does not report is not a difference.
    #[tokio::test]
    async fn status_compares_the_reported_attributes() {
        let cases = [
            ("as shipped", reported(json!({})), vec![]),
            (
                "TPM reported disabled",
                reported(json!({"TPMSecurityDeviceSupport": "Disabled"})),
                vec![(
                    "TPMSecurityDeviceSupport",
                    json!("Enabled"),
                    json!("Disabled"),
                )],
            ),
            (
                "GPU hidden from PCIe",
                reported(json!({"GpuExposeAsPcie": "Disabled"})),
                vec![("GpuExposeAsPcie", json!("Enabled"), json!("Disabled"))],
            ),
        ];
        for (scenario, current, differences) in cases {
            let bmc = Fixture::new("Ingrasys", "IGS-VR-NVL72", "system", "bmc")
                .bios("system", current, json!({}))
                .build()
                .await;
            let cx = bmc.cx().await;

            let status = IngrasysVeraRubinBios
                .status(&cx, &BiosSettings::default(), None)
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));

            let expected: Vec<BiosDiff> = differences
                .into_iter()
                .map(|(key, expected, actual)| BiosDiff {
                    key: key.to_string(),
                    expected,
                    actual: Some(actual),
                })
                .collect();
            assert_eq!(status.is_applied, expected.is_empty(), "{scenario}");
            assert_eq!(status.differences, expected, "{scenario}");
        }
    }
}
