/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    BootInterfaceSelector, BootOrder, BootOrderStatus, DriverOutcome, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;

use crate::boot_order::standard::StandardBootOrder;
use crate::boot_order::support::{
    RedfishBootOrderExt as _, boot_order, is_first, is_http_ipv4_option_for, reference,
};

/// Ingrasys Vera Rubin NVL compute trays: AMI firmware names the DPU's HTTP
/// option after the adapter, as in `UEFI: HTTP IPv4 Nvidia Network Adapter -
/// 38:C2:2D:47:D8:C8`, so it is found by its UEFI device path instead. The
/// boot order is staged on the system's advertised settings object.
pub(crate) struct IngrasysVeraRubinBootOrder;

#[async_trait]
impl<B: Bmc> BootOrder<B> for IngrasysVeraRubinBootOrder {
    fn standard(&self) -> &dyn BootOrder<B> {
        &StandardBootOrder
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        let mac = cx.boot_interface_mac_address(selector).await?;
        let order = boot_order(cx.system().await?);
        let options = cx.boot_options().await?;
        Ok(BootOrderStatus {
            boot_interface_first: options
                .iter()
                .find(|option| is_http_ipv4_option_for(option, mac))
                .is_some_and(|target| is_first(&order, reference(target))),
            disk_enabled: None,
            other_network_options_disabled: None,
        })
    }

    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        let mac = cx.boot_interface_mac_address(selector).await?;
        let options = cx.boot_options().await?;
        let target = options
            .iter()
            .find(|option| is_http_ipv4_option_for(option, mac))
            .ok_or_else(|| PlatformError::MissingBootOption {
                description: format!("UEFI HTTP IPv4 boot option for MAC {mac}"),
            })?;
        cx.stage_boot_option_first(boot_order(cx.system().await?), reference(target))
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{Fixture, FixtureBmc, body, path};

    const SYSTEM: &str = "/redfish/v1/Systems/system";
    const SETTINGS: &str = "/redfish/v1/Systems/system/Settings";
    const OPTIONS: &str = "/redfish/v1/Systems/system/BootOptions";
    const DPU_MAC: &str = "38:C2:2D:47:D8:C8";

    /// The tray's boot options as captured, as `(id, display name, UEFI device
    /// path)`, with the disk first in the boot order.
    const CAPTURED: &[(&str, &str, &str)] = &[
        (
            "0009",
            "ubuntu",
            "HD(1,GPT,C4D1F63C-CE9B-4E6E-ADAF-1BD0D7724C1B,0x800,0x100000)/\\EFI\\ubuntu\\shimaa64.efi",
        ),
        (
            "0001",
            "UEFI: HTTP IPv4 Realtek USB Ethernet Controller",
            "PcieRoot(0x17)/Pci(0x0,0x0)/USB(0x1,0x0)/USB(0x3,0x0)/MAC(00E04C688A89,0x0)/IPv4(0.0.0.0,0x0,DHCP,0.0.0.0,0.0.0.0,0.0.0.0)/Uri()",
        ),
        (
            "0007",
            "UEFI: PXE IPv4 Nvidia Network Adapter - 38:C2:2D:47:D8:C8",
            "PcieRoot(0x141)/Pci(0x0,0x0)/Pci(0x0,0x0)/MAC(38C22D47D8C8,0x1)/IPv4(0.0.0.0,0x0,DHCP,0.0.0.0,0.0.0.0,0.0.0.0)",
        ),
        (
            "0003",
            "UEFI: HTTP IPv4 Nvidia Network Adapter - 38:C2:2D:47:D8:C8",
            "PcieRoot(0x141)/Pci(0x0,0x0)/Pci(0x0,0x0)/MAC(38C22D47D8C8,0x1)/IPv4(0.0.0.0,0x0,DHCP,0.0.0.0,0.0.0.0,0.0.0.0)/Uri()",
        ),
    ];

    /// A system listing `options` in its boot order, in the order given.
    async fn fixture(options: &[(&str, &str, &str)]) -> FixtureBmc {
        let link = |id: &str| format!("{OPTIONS}/{id}");
        let order: Vec<_> = options.iter().map(|(id, ..)| format!("Boot{id}")).collect();
        let members: Vec<Value> = options
            .iter()
            .map(|(id, ..)| json!({"@odata.id": link(id)}))
            .collect();
        let mut fixture = Fixture::new("Ingrasys", "IGS-VR-NVL72", "system", "bmc")
            .document(
                SYSTEM,
                json!({
                    "@odata.id": SYSTEM, "Id": "system", "Name": "system",
                    "@Redfish.Settings": {"SettingsObject": {"@odata.id": SETTINGS}},
                    "Boot": {"BootOrder": order, "BootOptions": {"@odata.id": OPTIONS}}
                }),
            )
            .document(
                SETTINGS,
                json!({"@odata.id": SETTINGS, "Id": "Settings", "Name": "Settings"}),
            )
            .document(
                OPTIONS,
                json!({
                    "@odata.id": OPTIONS, "Name": "Boot Options",
                    "@odata.type": "#BootOptionCollection.BootOptionCollection",
                    "Members": members
                }),
            );
        for (id, name, device_path) in options {
            fixture = fixture.document(
                &link(id),
                json!({
                    "@odata.id": link(id), "Id": id, "Name": name,
                    "BootOptionReference": format!("Boot{id}"),
                    "DisplayName": name, "UefiDevicePath": device_path
                }),
            );
        }
        fixture.build().await
    }

    /// The DPU's HTTP option is the one whose device path is IPv4 HTTP through
    /// its MAC: not the PXE option on the same MAC, and not another
    /// interface's HTTP option.
    #[tokio::test]
    async fn the_http_option_is_found_by_its_device_path() {
        let selector = BootInterfaceSelector::Mac(DPU_MAC.parse().expect("valid MAC"));
        let bmc = fixture(CAPTURED).await;
        let cx = bmc.cx().await;

        let status = IngrasysVeraRubinBootOrder.status(&cx, &selector).await;
        assert!(!status.expect("status reads").boot_interface_first);
        IngrasysVeraRubinBootOrder
            .configure(&cx, &selector)
            .await
            .expect("configure stages the boot order");
        let writes = bmc.writes();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(path(&writes[0]), SETTINGS);
        assert_eq!(body(&writes[0])["Boot"]["BootOrder"][0], "Boot0003");

        let http_first: Vec<_> = [CAPTURED[3]]
            .iter()
            .chain(&CAPTURED[..3])
            .copied()
            .collect();
        let bmc = fixture(&http_first).await;
        let status = IngrasysVeraRubinBootOrder
            .status(&bmc.cx().await, &selector)
            .await;
        assert!(status.expect("status reads").boot_interface_first);

        let other = BootInterfaceSelector::Mac("38:C2:2D:47:D8:C9".parse().expect("valid MAC"));
        let bmc = fixture(CAPTURED).await;
        let configured = IngrasysVeraRubinBootOrder
            .configure(&bmc.cx().await, &other)
            .await;
        assert!(
            matches!(configured, Err(PlatformError::MissingBootOption { .. })),
            "{configured:?}"
        );
        assert!(bmc.writes().is_empty());
    }
}
