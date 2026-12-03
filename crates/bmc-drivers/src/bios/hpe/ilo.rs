/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    Bios, BiosAttributePattern, BiosSettings, BiosStatus, BootInterfaceSelector, DriverOutcome,
    FixedBiosSettings, IpAddressFamily, OpCx, PlatformError,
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
        exact(ATTRIBUTES).chain([TPM_OPERATION, TPM_VISIBILITY].map(BiosAttributePattern::Exact)),
    )
}

/// IPv6 HTTP attributes are mandatory even when absent from the active BIOS.
/// The platform owns these values; a site profile cannot disable the protocol.
fn ipv6_settings(current: &BiosSettings, profile: &BiosSettings) -> BiosSettings {
    let mut desired = expected(ATTRIBUTES, current, profile, &reserved());
    for (key, value) in bmc_platform::HPE_IPV6_BOOT_POLICY {
        desired.attributes.insert(key.into(), value.into());
    }
    desired
}

#[async_trait]
impl<B: Bmc> Bios<B> for IloBios
where
    B::Error: ActionError,
{
    fn standard(&self) -> &dyn Bios<B> {
        &StandardBios
    }

    fn supports_ipv6_http_boot(&self) -> bool {
        true
    }

    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        let mut attributes = reserved();
        attributes.extend(FixedBiosSettings::new(
            bmc_platform::HPE_IPV6_BOOT_POLICY.map(|(key, _)| BiosAttributePattern::Exact(key)),
        ));
        attributes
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

    async fn apply_for_family(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> Result<DriverOutcome, PlatformError> {
        if family == IpAddressFamily::Ipv4 {
            return self.apply(cx, profile, boot_interface).await;
        }
        let current = cx.current_bios_settings().await?;
        let mut desired = ipv6_settings(&current, profile);
        desired.attributes.extend(tpm_clear().attributes);
        cx.stage_bios_attributes(&desired.attributes).await
    }

    async fn status_for_family(
        &self,
        cx: &OpCx<'_, B>,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> Result<BiosStatus, PlatformError> {
        if family == IpAddressFamily::Ipv4 {
            return self.status(cx, profile, boot_interface).await;
        }
        let current = cx.current_bios_settings().await?;
        Ok(compare(&current, &ipv6_settings(&current, profile)))
    }

    async fn clear_tpm(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        cx.stage_bios_attributes(&tpm_clear().attributes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bios::support::assert_apply_requests_tpm_clear;
    use crate::test_support::{Fixture, body, path};

    /// An omitted HTTP attribute is optional for IPv4 but blocks IPv6 readiness.
    /// Explicit IPv6 setup must stage it despite the driver's reserved-key policy.
    #[tokio::test]
    async fn ipv6_requires_unreported_http_support() {
        let bmc = Fixture::new("HPE", "", "1", "1")
            .bios(
                "1",
                json!({"PrebootNetworkEnvPolicy": "Auto", "Ipv6ConfigPolicy": "Automatic"}),
                json!({}),
            )
            .build()
            .await;
        let cx = bmc.cx().await;
        assert!(
            IloBios
                .status(&cx, &BiosSettings::default(), None)
                .await
                .expect("IPv4 status is readable")
                .is_applied
        );

        // A site profile cannot weaken the protocol required by the boot family.
        let profile = BiosSettings {
            attributes: [("HttpSupport".into(), json!("Disabled"))].into(),
        };
        let status = IloBios
            .status_for_family(&cx, &profile, None, IpAddressFamily::Ipv6)
            .await
            .expect("IPv6 status is readable");
        assert!(!status.is_applied);
        assert_eq!(
            status.differences,
            vec![bmc_platform::BiosDiff {
                key: "HttpSupport".into(),
                expected: json!("Auto"),
                actual: None,
            }]
        );
        assert!(bmc.writes().is_empty(), "status must not change firmware");

        IloBios
            .apply_for_family(&cx, &profile, None, IpAddressFamily::Ipv6)
            .await
            .expect("IPv6 policy stages successfully");
        let writes = bmc.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(path(&writes[0]), "/redfish/v1/Systems/1/Bios/Settings");
        // Already-active IPv6 policy values need no redundant write.
        assert_eq!(
            body(&writes[0]),
            json!({"Attributes": {
                "HttpSupport": "Auto", "Tpm2Operation": "Clear", "TpmVisibility": "Visible",
            }})
        );
    }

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
