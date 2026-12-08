/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    Bios, BiosAttributePattern, BiosSettings, BiosStatus, BootInterfaceSelector, DriverOutcome,
    FixedBiosSettings, OpCx, PlatformError,
};
use nv_redfish::core::{ActionError, Bmc};
use serde_json::json;

use crate::bios::attributes::BiosAttribute;
use crate::bios::standard::StandardBios;
use crate::bios::support::{compare, exact, expected, settings};
use crate::resources::RedfishResourcesExt as _;

/// HPE iLO BIOS behavior: staged settings are left in place rather than
/// reverted, and the TPM is cleared through BIOS attributes.
pub(crate) struct IloBios;

/// The virtualization keys differ by CPU vendor, so each BIOS reports only
/// some of them.
const ATTRIBUTES: &[BiosAttribute] = &[
    BiosAttribute::string("IntelProcVtd", "Enabled"),
    BiosAttribute::string("ProcAmdIoVt", "Enabled"),
    BiosAttribute::string("ProcVirtualization", "Enabled"),
    BiosAttribute::string("Dhcpv4", "Enabled"),
    BiosAttribute::string("HttpSupport", "Auto"),
];

const TPM_OPERATION: &str = "Tpm2Operation";
const TPM_VISIBILITY: &str = "TpmVisibility";

fn tpm_clear() -> BiosSettings {
    settings([
        (TPM_OPERATION, json!("Clear")),
        (TPM_VISIBILITY, json!("Visible")),
    ])
}

fn reserved() -> FixedBiosSettings {
    FixedBiosSettings::new(
        exact(ATTRIBUTES)
            .chain([TPM_OPERATION, TPM_VISIBILITY].map(BiosAttributePattern::Exact)),
    )
}

#[async_trait]
impl<B: Bmc> Bios<B> for IloBios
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
        let mut settings = expected(ATTRIBUTES, &current, profile, &reserved());
        settings.attributes.extend(tpm_clear().attributes);
        cx.stage_bios_attributes(&settings.attributes).await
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

    async fn clear_pending(&self, _cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        Ok(DriverOutcome::complete())
    }

    async fn clear_tpm(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        cx.stage_bios_attributes(&tpm_clear().attributes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bios::support::assert_apply_requests_tpm_clear;

    /// Setup clears the TPM on this platform, and the clear request's TPM
    /// values win over a profile's.
    #[tokio::test]
    async fn apply_requests_a_tpm_clear_status_does_not_compare() {
        assert_apply_requests_tpm_clear(
            &IloBios,
            ATTRIBUTES,
            json!({"TpmVisibility": "Hidden"}),
            json!({"Tpm2Operation": "NoAction"}),
            json!({"Tpm2Operation": "Clear", "TpmVisibility": "Visible"}),
        )
        .await;
    }
}
