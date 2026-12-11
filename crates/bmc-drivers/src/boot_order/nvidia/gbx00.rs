/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    BootInterfaceSelector, BootOrder, BootOrderStatus, DriverOutcome, OpCx, PlatformError,
    gbx00_http_boot_option_matches, gbx00_ordered_boot_options,
};
use mac_address::MacAddress;
use nv_redfish::computer_system::BootOption;
use nv_redfish::core::Bmc;
use nv_redfish::schema::computer_system::BootUpdate;

use crate::boot_order::nvidia::{boots, settings_override, write_settings_boot_order};
use crate::boot_order::standard::StandardBootOrder;
use crate::boot_order::support::{RedfishBootOrderExt as _, boot_order, persistent_device};

/// NVIDIA GB200 and GB300 tray boot behavior.
///
/// Overrides and the boot order go through the system's `Settings` object.
/// The DPU's HTTP option is matched by its UEFI device path, since newer
/// firmware renames it, as in `(S22/B1/D0/F0) UEFI HTTP IPv4 ... - <MAC>`.
pub(crate) struct Gbx00BootOrder;

/// Parse the selected interface's MAC before applying the shared GBx00 match.
fn is_http_option_for<B: Bmc>(option: &BootOption<B>, mac: &str) -> bool {
    mac.parse::<MacAddress>()
        .is_ok_and(|mac| gbx00_http_boot_option_matches(option, mac))
}

/// Writes the boot order with `option` moved to the front.
async fn option_first<B: Bmc>(
    cx: &OpCx<'_, B>,
    option: &BootOption<B>,
) -> Result<DriverOutcome, PlatformError> {
    let id = option.raw().id.clone();
    let mut order = boot_order(cx.system().await?);
    order.retain(|entry| *entry != id);
    order.insert(0, id);
    write_settings_boot_order(cx, order).await
}

#[async_trait]
impl<B: Bmc> BootOrder<B> for Gbx00BootOrder {
    fn standard(&self) -> &dyn BootOrder<B> {
        &StandardBootOrder
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        let mac = cx.boot_interface_mac(selector).await?;
        let order = boot_order(cx.system().await?);
        let options = cx.boot_options().await?;
        let listed = gbx00_ordered_boot_options(&order, &options)?;
        let expected = listed
            .iter()
            .find(|option| is_http_option_for(option, &mac));
        Ok(BootOrderStatus {
            boot_interface_first: expected
                .zip(listed.first())
                .is_some_and(|(expected, first)| expected.raw().id == first.raw().id),
            disk_enabled: None,
            other_network_options_disabled: None,
        })
    }

    async fn set_override(
        &self,
        cx: &OpCx<'_, B>,
        override_setting: &BootUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        let Some(device) = persistent_device(override_setting) else {
            return settings_override(cx, override_setting, false).await;
        };
        let options = cx.boot_options().await?;
        let option = options
            .iter()
            .find(|option| boots(option, device))
            .ok_or_else(|| PlatformError::MissingBootOption {
                description: format!("{device:?} boot option"),
            })?;
        option_first(cx, option).await
    }

    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        let mac = cx.boot_interface_mac(selector).await?;
        let options = cx.boot_options().await?;
        let option = options
            .iter()
            .find(|option| is_http_option_for(option, &mac))
            .ok_or_else(|| PlatformError::MissingBootOption {
                description: format!("UEFI HTTP IPv4 boot option for MAC {mac}"),
            })?;
        option_first(cx, option).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, body, path};

    /// GBx00 resolves references before Id aliases and waits for complete
    /// inventory. Its legacy name fallback still accepts disabled options and
    /// stages the selected resource Id through Settings, not the live System.
    #[tokio::test]
    async fn gbx00_order_resolution_preserves_settings_and_option_policy() {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        const SETTINGS: &str = "/redfish/v1/Systems/1/Settings";
        const OPTIONS: &str = "/redfish/v1/Systems/1/BootOptions";
        for (name, order, expected_ready) in [
            // The disk's colliding Id cannot shadow the HTTP reference.
            ("explicit reference", ["HttpRef", "DiskRef"], Some(true)),
            // Older firmware uses resource Ids with descriptive suffixes.
            (
                "Id alias",
                ["HttpId: port description", "DiskRef"],
                Some(true),
            ),
            // An unresolved tail is not a complete firmware enumeration.
            ("missing tail", ["HttpRef", "missing"], None),
            // Reordering retains the existing Settings and resource-Id write policy.
            ("stage first", ["DiskRef", "HttpId"], Some(false)),
        ] {
            let bmc = Fixture::new("NVIDIA", "GB200", "1", "1")
                .document(SYSTEM, json!({"@odata.id": SYSTEM, "Id":"1", "Name":"System",
                    "@Redfish.Settings":{"SettingsObject":{"@odata.id":SETTINGS}},
                    "Boot":{"BootOrder":order, "BootOptions":{"@odata.id":OPTIONS}}}))
                .document(SETTINGS, json!({"@odata.id":SETTINGS, "Id":"Settings", "Name":"Settings"}))
                .document(OPTIONS, json!({"@odata.id":OPTIONS, "Name":"Boot Options",
                    "@odata.type":"#BootOptionCollection.BootOptionCollection", "Members":[
                        {"@odata.id":format!("{OPTIONS}/disk")}, {"@odata.id":format!("{OPTIONS}/http")}
                    ]}))
                .document(&format!("{OPTIONS}/disk"), json!({
                    "@odata.id":format!("{OPTIONS}/disk"), "Id":"HttpRef", "Name":"Disk",
                    "BootOptionReference":"DiskRef", "DisplayName":"Disk", "UefiDevicePath":"HD(1)"}))
                // Empty path invokes the legacy name; disabled remains eligible.
                .document(&format!("{OPTIONS}/http"), json!({
                    "@odata.id":format!("{OPTIONS}/http"), "Id":"HttpId", "Name":"HTTP",
                    "BootOptionReference":"HttpRef", "BootOptionEnabled":false,
                    "DisplayName":"UEFI HTTPv4 (MAC:B83FD2D7F74A)", "UefiDevicePath":""}))
                .build().await;
            let cx = bmc.cx().await;
            let selector = BootInterfaceSelector::Mac("B8:3F:D2:D7:F7:4A".parse().expect("MAC"));
            let result = Gbx00BootOrder.status(&cx, &selector).await;
            match expected_ready {
                Some(expected) => {
                    assert_eq!(result.expect(name).boot_interface_first, expected, "{name}")
                }
                None => assert!(
                    matches!(result, Err(PlatformError::NotReady { .. })),
                    "{name}: {result:?}"
                ),
            }
            assert!(bmc.writes().is_empty(), "status must be read-only");
            if expected_ready == Some(false) {
                Gbx00BootOrder
                    .configure(&cx, &selector)
                    .await
                    .expect("stage HTTP first");
                let writes = bmc.writes();
                assert_eq!(writes.len(), 1);
                assert_eq!(path(&writes[0]), SETTINGS);
                assert_eq!(
                    body(&writes[0]),
                    json!({"Boot":{"BootOrder":["HttpId", "DiskRef"]}})
                );
            }
        }
    }
}
