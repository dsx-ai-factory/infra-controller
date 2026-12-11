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

use crate::bios::standard::StandardBios;
use crate::bios::support::{RedfishBiosExt as _, compare, settings, with_profile};
use crate::resources::RedfishResourcesExt as _;

/// Enables LP30 network boot from the CX9/BF NIC.
pub(crate) struct LpxBios;

const UEFI_PASSWORD_NAME: &str = "AdminPassword";
const MASK_LOW: &str = "OpRomRpDisMask_low";
const MASK_HIGH: &str = "OpRomRpDisMask_high";
const PE2_PORT_A: u32 = 1 << 16;

fn reserved() -> FixedBiosSettings {
    FixedBiosSettings::new([
        BiosAttributePattern::Exact(MASK_LOW),
        BiosAttributePattern::Exact(MASK_HIGH),
    ])
}

fn expected_settings(
    current: &BiosSettings,
    profile: &BiosSettings,
) -> Result<BiosSettings, PlatformError> {
    let mask = |name| {
        let value = current
            .attributes
            .get(name)
            .ok_or_else(|| PlatformError::InvalidResponse {
                message: format!("LP30 BIOS is missing required attribute {name}"),
            })?;
        value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| PlatformError::InvalidResponse {
                message: format!("LP30 BIOS {name} must be an unsigned 32-bit integer"),
            })
    };
    let (low, high) = (mask(MASK_LOW)?, mask(MASK_HIGH)?);
    // The firmware's zero-mask default leaves the boot NIC disabled.
    let (low, high) = if low == 0 && high == 0 {
        (0xffff_00ff, u32::MAX)
    } else {
        (low, high)
    };
    let low = low & !PE2_PORT_A;
    // Do not fall back to the firmware default and disable the boot NIC again.
    if low == 0 && high == 0 {
        return Err(PlatformError::InvalidResponse {
            message: "LP30 BIOS option-ROM masks would both be zero; cannot enable the boot NIC"
                .to_string(),
        });
    }
    Ok(with_profile(
        settings([(MASK_LOW, json!(low)), (MASK_HIGH, json!(high))]),
        profile,
        &reserved(),
    ))
}

#[async_trait]
impl<B: Bmc> Bios<B> for LpxBios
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
        let current = cx.reported_bios_settings().await?;
        cx.stage_bios_attributes(&expected_settings(&current, profile)?.attributes)
            .await
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        _boot_interface: Option<&BootInterfaceSelector>,
    ) -> Result<BiosStatus, PlatformError> {
        let current = cx.reported_bios_settings().await?;
        Ok(compare(&current, &expected_settings(&current, profile)?))
    }

    async fn change_uefi_password(
        &self,
        cx: &OpCx<'_, B>,
        current_password: &str,
        new_password: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        cx.change_bios_password(UEFI_PASSWORD_NAME, current_password, new_password)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enables_the_boot_nic_without_disabling_other_ports() {
        let cases: [(&str, u32, u32, u32, u32); 4] = [
            ("PE1 default", 0xffff_00ff, u32::MAX, 0xfffe_00ff, u32::MAX),
            (
                "already enabled",
                0xfffe_00ff,
                u32::MAX,
                0xfffe_00ff,
                u32::MAX,
            ),
            ("custom ports", 0xffff_feff, 0x1234, 0xfffe_feff, 0x1234),
            ("zero default", 0, 0, 0xfffe_00ff, u32::MAX),
        ];
        for (scenario, low, high, wanted_low, wanted_high) in cases {
            let current = settings([(MASK_LOW, json!(low)), (MASK_HIGH, json!(high))]);
            let profile = settings([(MASK_LOW, json!(u32::MAX))]);
            let wanted = expected_settings(&current, &profile).unwrap();
            assert_eq!(wanted.attributes[MASK_LOW], json!(wanted_low), "{scenario}");
            assert_eq!(
                wanted.attributes[MASK_HIGH],
                json!(wanted_high),
                "{scenario}"
            );
        }
    }
}
