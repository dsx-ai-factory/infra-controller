/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    BootInterfaceSelector, BootOrder, BootOrderStatus, DriverOutcome, OpCx, PlatformError,
};
use mac_address::MacAddress;
use nv_redfish::computer_system::BootOption;
use nv_redfish::core::Bmc;
use nv_redfish::schema::computer_system::BootUpdate;

use crate::boot_order::nvidia::{boots, settings_override};
use crate::boot_order::standard::StandardBootOrder;
use crate::boot_order::support::{
    RedfishBootOrderExt as _, boot_order, listed_options, matches_http_ipv4_device_path,
    persistent_device, reference, uefi_device_path,
};

/// LP30 uses enabled HTTP IPv4 boot options selected by NIC MAC.
pub(crate) struct LpxBootOrder;

fn is_http_option_for<B: Bmc>(option: &BootOption<B>, mac: MacAddress) -> bool {
    option.enabled() != Some(false)
        && uefi_device_path(option).is_some_and(|path| matches_http_ipv4_device_path(path, mac))
}

#[async_trait]
impl<B: Bmc> BootOrder<B> for LpxBootOrder {
    fn standard(&self) -> &dyn BootOrder<B> {
        &StandardBootOrder
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        let mac = cx
            .boot_interface_mac(selector)
            .await?
            .parse()
            .map_err(|_| PlatformError::Unsupported)?;
        let order = boot_order(cx.system().await?);
        let options = cx.boot_options().await?;
        let listed = listed_options(&order, &options)?;
        Ok(BootOrderStatus {
            boot_interface_first: listed
                .first()
                .is_some_and(|option| is_http_option_for(option, mac)),
            disk_enabled: None,
            other_network_options_disabled: None,
        })
    }

    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        let mac = cx
            .boot_interface_mac(selector)
            .await?
            .parse()
            .map_err(|_| PlatformError::Unsupported)?;
        let options = cx.boot_options().await?;
        let option = options
            .iter()
            .find(|option| is_http_option_for(option, mac))
            .ok_or_else(|| PlatformError::MissingBootOption {
                description: format!("enabled UEFI HTTP IPv4 boot option for MAC {mac}"),
            })?;
        cx.stage_boot_option_first(boot_order(cx.system().await?), reference(option))
            .await
    }

    async fn set_override(
        &self,
        cx: &OpCx<'_, B>,
        setting: &BootUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        let Some(device) = persistent_device(setting) else {
            return settings_override(cx, setting, false).await;
        };
        let options = cx.boot_options().await?;
        let option = options
            .iter()
            .find(|option| option.enabled() != Some(false) && boots(option, device))
            .ok_or_else(|| PlatformError::MissingBootOption {
                description: format!("enabled {device:?} boot option"),
            })?;
        cx.stage_boot_option_first(boot_order(cx.system().await?), reference(option))
            .await
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, FixtureBmc, body, path};

    const SYSTEM: &str = "/redfish/v1/Systems/System_0";
    const SETTINGS: &str = "/redfish/v1/Systems/System_0/Settings";
    const OPTIONS: &str = "/redfish/v1/Systems/System_0/BootOptions";
    const HTTP_PATH: &str = "PciRoot(0x21)/MAC(147830116447,0x1)/IPv4(0.0.0.0)/Uri()";

    async fn fixture() -> FixtureBmc {
        let http = format!("{OPTIONS}/0009");
        let disk = format!("{OPTIONS}/0003");
        Fixture::new("NVIDIA", "LP30", "System_0", "BMC_0")
            .document(
                SYSTEM,
                json!({
                    "@odata.id": SYSTEM, "Id": "System_0", "Name": "System",
                    "@Redfish.Settings": {"SettingsObject": {"@odata.id": SETTINGS}},
                    "Boot": {"BootOrder": ["Boot0003", "Boot0009"], "BootOptions": {"@odata.id": OPTIONS}}
                }),
            )
            .document(
                OPTIONS,
                json!({
                    "@odata.id": OPTIONS, "Name": "Boot options",
                    "@odata.type": "#BootOptionCollection.BootOptionCollection",
                    "Members": [{"@odata.id": http}, {"@odata.id": disk}]
                }),
            )
            .document(
                &http,
                json!({
                    "@odata.id": http, "Id": "0009", "Name": "HTTP",
                    "BootOptionReference": "Boot0009", "BootOptionEnabled": true,
                    "DisplayName": "UEFI HTTPv4 (MAC:147830116447)", "UefiDevicePath": HTTP_PATH
                }),
            )
            .document(
                &disk,
                json!({
                    "@odata.id": disk, "Id": "0003", "Name": "Disk",
                    "BootOptionReference": "Boot0003", "UefiDevicePath": "HD(1,GPT,example)"
                }),
            )
            .build()
            .await
    }

    #[tokio::test]
    async fn lpx_http_boot_stages_the_option_reference_first() {
        let bmc = fixture().await;
        let cx = bmc.cx().await;
        let selector = BootInterfaceSelector::Mac("14:78:30:11:64:47".parse().unwrap());
        assert!(
            !LpxBootOrder
                .status(&cx, &selector)
                .await
                .unwrap()
                .boot_interface_first
        );
        LpxBootOrder.configure(&cx, &selector).await.unwrap();
        let writes = bmc.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].method, Method::PATCH);
        assert_eq!(path(&writes[0]), SETTINGS);
        assert_eq!(
            body(&writes[0]),
            json!({"Boot": {"BootOrder": ["Boot0009", "Boot0003"]}})
        );
    }
}
