/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::collections::HashSet;

use async_trait::async_trait;
use bmc_platform::{
    BiosAttributePattern, BootInterfaceSelector, BootOrder, BootOrderStatus, DriverOutcome,
    FixedBiosSettings, HpeBootOrder, IpAddressFamily, OpCx, PlatformError,
};
use nv_redfish::computer_system::ComputerSystemUpdate;
use nv_redfish::core::Bmc;
use nv_redfish::oem::hpe::server_boot_settings::HpeServerBootSettingsUpdate;
use nv_redfish::schema::computer_system::{BootSource, BootUpdate};
use serde_json::json;

use crate::boot_order::standard::StandardBootOrder;
use crate::boot_order::support::{RedfishBootOrderExt as _, reference};
use crate::resources::{RedfishResourcesExt as _, attribute_map};

/// HPE iLO boot behavior.
///
/// iLO rejects `BootSourceOverride` writes. A UEFI HTTP URI is pinned through
/// BIOS attributes; any other override moves the target's category to the
/// front of the persistent boot order.
pub(crate) struct IloBootOrder;

const URL_BOOT_FILE: &str = "UrlBootFile";
const PRE_BOOT_NETWORK: &str = "PreBootNetwork";

#[async_trait]
impl<B: Bmc> BootOrder<B> for IloBootOrder {
    fn supports_ipv6_http_boot_order(&self) -> bool {
        true
    }

    fn standard(&self) -> &dyn BootOrder<B> {
        &StandardBootOrder
    }

    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::new([URL_BOOT_FILE, PRE_BOOT_NETWORK].map(BiosAttributePattern::Exact))
    }

    async fn set_override(
        &self,
        cx: &OpCx<'_, B>,
        override_setting: &BootUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        if let Some(uri) = override_setting.http_boot_uri.as_deref() {
            return cx
                .stage_bios_attributes(&attribute_map([
                    (URL_BOOT_FILE, json!(uri)),
                    (PRE_BOOT_NETWORK, json!("IPv4")),
                ]))
                .await;
        }
        let category = match override_setting.boot_source_override_target {
            Some(BootSource::Pxe | BootSource::UefiHttp) => "nic.",
            Some(BootSource::Hdd) => "hd.",
            _ => return Err(PlatformError::Unsupported),
        };
        set_persistent_boot_first(cx, category).await
    }

    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        self.status_for_family(cx, selector, IpAddressFamily::Ipv4)
            .await
    }

    async fn status_for_family(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<BootOrderStatus, PlatformError> {
        let (eligible, order) = http_inventory(cx, selector, family).await?;
        if eligible.is_empty() && family == IpAddressFamily::Ipv4 {
            return Err(missing_http_option(selector, family));
        }
        Ok(BootOrderStatus {
            // A successful read with no eligible IPv6 option is a setup
            // mismatch, not a failed read. Never equate two empty options.
            boot_interface_first: order
                .entries
                .as_ref()
                .and_then(|entries| entries.first())
                .is_some_and(|first| eligible.contains(first)),
            disk_enabled: None,
            other_network_options_disabled: None,
        })
    }

    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        self.configure_for_family(cx, selector, IpAddressFamily::Ipv4)
            .await
    }

    /// Swap the HTTP option into the first slot. For IPv6 the controller must
    /// reread after a refusal during POST before it can decide to restart.
    async fn configure_for_family(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<DriverOutcome, PlatformError> {
        let (eligible, HpeBootOrder { entries, etag }) =
            http_inventory(cx, selector, family).await?;
        let system = cx.system().await?.raw();
        let mut order = entries.unwrap_or_default();
        // BootOptions can contain multiple HTTP entries for a NIC, including
        // entries iLO does not allow in BootOrder. Prefer the earliest listed match.
        let position = order
            .iter()
            .position(|entry| eligible.contains(entry))
            .ok_or_else(|| missing_http_option(selector, family))?;
        if position == 0 {
            return Ok(DriverOutcome::complete());
        }
        // IPv6 replaces the complete order using one exact observed revision.
        // IPv4 keeps its existing optional-tag compatibility behavior.
        let etag = if family == IpAddressFamily::Ipv6 {
            Some(
                etag.as_ref()
                    .filter(|tag| is_single_entity_tag(&tag.to_string()))
                    .ok_or_else(|| PlatformError::NotSent {
                        source: Box::new(PlatformError::NotReady {
                            message:
                                "iLO did not report a single ETag for the persistent boot order"
                                    .into(),
                        }),
                    })?,
            )
        } else {
            etag.as_ref()
        };
        order.swap(0, position);
        let update = ComputerSystemUpdate::builder()
            .with_boot(BootUpdate::builder().with_boot_order(order).build())
            .build();
        match cx
            .service_root()
            .compat()
            .update::<_, serde_json::Value>(&system.odata_id, etag, &update)
            .await
            .map(DriverOutcome::from)
            .map_err(|error| cx.map_redfish_error(error.into()))
        {
            Err(PlatformError::Bmc {
                status,
                message_id,
                message,
                ..
            }) if status != 412
                && (message_id
                    .as_deref()
                    .is_some_and(|id| id.ends_with(UNABLE_TO_MODIFY_DURING_POST))
                    || message.contains(UNABLE_TO_MODIFY_DURING_POST)) =>
            {
                if family == IpAddressFamily::Ipv6 {
                    Err(PlatformError::NotReady {
                        message: "iLO refused the IPv6 boot-order write during POST".into(),
                    })
                } else {
                    // IPv4 retains its existing POST recovery behavior.
                    Ok(DriverOutcome::complete())
                }
            }
            result => result,
        }
    }
}

const UNABLE_TO_MODIFY_DURING_POST: &str = "UnableToModifyDuringSystemPOST";

/// Do not combine references resolved during a System change with a newer
/// order. This brackets IPv6 discovery; independent BootOptions changes still
/// require firmware cooperation and cannot be made atomic by a System ETag.
async fn http_inventory<B: Bmc>(
    cx: &OpCx<'_, B>,
    selector: &BootInterfaceSelector,
    family: IpAddressFamily,
) -> Result<(HashSet<String>, HpeBootOrder), PlatformError> {
    let system = cx.system().await?.raw();
    let before = if family == IpAddressFamily::Ipv6 {
        Some(
            HpeBootOrder::read(cx.service_root(), &system.odata_id)
                .await
                .map_err(|error| cx.map_redfish_error(error))?,
        )
    } else {
        None
    };
    let eligible = http_references(cx, selector, family).await?;
    let after = HpeBootOrder::read(cx.service_root(), &system.odata_id)
        .await
        .map_err(|error| cx.map_redfish_error(error))?;
    if before.is_some_and(|before| {
        before.entries != after.entries
            || before.etag.as_ref().map(ToString::to_string)
                != after.etag.as_ref().map(ToString::to_string)
    }) {
        return Err(PlatformError::NotSent {
            source: Box::new(PlatformError::NotReady {
                message: "iLO boot order changed during IPv6 option discovery".into(),
            }),
        });
    }
    Ok((eligible, after))
}

/// A wildcard or list would accept another writer's revision. Preserve a
/// single quoted tag, including Redfish's permitted uppercase weak prefix.
fn is_single_entity_tag(value: &str) -> bool {
    value
        .strip_prefix("W/")
        .unwrap_or(value)
        .strip_prefix('"')
        .and_then(|quoted| quoted.strip_suffix('"'))
        .is_some_and(|opaque| {
            opaque
                .bytes()
                .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte) || byte >= 0x80)
        })
}

/// Enabled HTTP boot references for the requested interface and family.
/// Collection order describes inventory, not which option should boot first.
async fn http_references<B: Bmc>(
    cx: &OpCx<'_, B>,
    selector: &BootInterfaceSelector,
    family: IpAddressFamily,
) -> Result<HashSet<String>, PlatformError> {
    let mac = cx.boot_interface_mac(selector).await?;
    let address =
        mac.parse::<mac_address::MacAddress>()
            .map_err(|_| PlatformError::InvalidResponse {
                message: format!("invalid boot interface MAC {mac}"),
            })?;
    Ok(cx
        .boot_options()
        .await?
        .iter()
        .filter(|option| bmc_platform::hpe_http_boot_option_matches(option, address, family))
        .map(|option| reference(option).to_string())
        .collect())
}

fn missing_http_option(selector: &BootInterfaceSelector, family: IpAddressFamily) -> PlatformError {
    PlatformError::MissingBootOption {
        description: format!("HTTP {family:?} for {selector:?}"),
    }
}

/// Moves every persistent boot entry naming `category` to the front.
async fn set_persistent_boot_first<B: Bmc>(
    cx: &OpCx<'_, B>,
    category: &str,
) -> Result<DriverOutcome, PlatformError> {
    let boot = cx
        .bios()
        .await?
        .oem_hpe()
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?
        .boot_settings()
        .await
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?;
    let order =
        boot.persistent_boot_config_order()
            .ok_or_else(|| PlatformError::InvalidResponse {
                message: "HPE boot settings report no PersistentBootConfigOrder".to_string(),
            })?;
    let order = category_first(order, category);
    boot.settings()
        .await
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?
        .update(
            &HpeServerBootSettingsUpdate::builder()
                .with_persistent_boot_config_order(order)
                .build(),
        )
        .await
        .map(DriverOutcome::from)
        .map_err(|error| cx.map_redfish_error(error))
}

/// Each entry naming `category` is inserted at the front as it is met, so
/// matching entries end up first in reverse order.
fn category_first(order: &[String], category: &str) -> Vec<String> {
    let mut reordered = Vec::with_capacity(order.len());
    for entry in order {
        if entry.to_ascii_lowercase().contains(category) {
            reordered.insert(0, entry.clone());
        } else {
            reordered.push(entry.clone());
        }
    }
    reordered
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, body, path};

    /// iLO 5 v2.72 answers `If-Match: *` with 412, so the boot order goes
    /// with the system's own ETag.
    #[tokio::test]
    async fn the_boot_order_is_written_with_the_system_etag() {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        const BOOT_OPTIONS: &str = "/redfish/v1/Systems/1/BootOptions";
        let option = |id: &str, name: &str| {
            json!({"@odata.id": format!("{BOOT_OPTIONS}/{id}"), "Id": id, "Name": id,
                   "BootOptionReference": format!("Boot{id}"), "DisplayName": name})
        };
        let inventory = |order: &[&str]| {
            Fixture::new("HPE", "", "1", "1")
            .document(
                SYSTEM,
                json!({"@odata.id": SYSTEM, "@odata.etag": "W/\"B01D9781\"", "Id": "1",
                       "Name": "Computer System",
                       "Boot": {"BootOrder": order,
                                "BootOptions": {"@odata.id": BOOT_OPTIONS}}}),
            )
            .document(
                BOOT_OPTIONS,
                json!({"@odata.id": BOOT_OPTIONS, "Name": "Boot Options",
                       "@odata.type": "#BootOptionCollection.BootOptionCollection",
                       "Members": [{"@odata.id": format!("{BOOT_OPTIONS}/0001")},
                                   {"@odata.id": format!("{BOOT_OPTIONS}/0002")},
                                   {"@odata.id": format!("{BOOT_OPTIONS}/0004")},
                                   {"@odata.id": format!("{BOOT_OPTIONS}/0005")},
                                   {"@odata.id": format!("{BOOT_OPTIONS}/0003")}]}),
            )
            // Both are valid HTTPv6 entries: 0004 is absent from persistent
            // order, while 0005 ranks below 0003 despite appearing before it here.
            .document(&format!("{BOOT_OPTIONS}/0004"),
                option("0004", "HTTP IPv6 Network Adapter - B8:3F:D2:D7:F7:4A"))
            .document(&format!("{BOOT_OPTIONS}/0005"),
                option("0005", "HTTP IPv6 Network Adapter - B8:3F:D2:D7:F7:4A"))
            .document(&format!("{BOOT_OPTIONS}/0001"), {
                // A misleading label must not turn a same-port PXE path into HTTP.
                let mut pxe = option("0001", "HTTP IPv6 Network Adapter - B8:3F:D2:D7:F7:4A");
                pxe["UefiDevicePath"] = json!("MAC(B83FD2D7F74A,0x1)/IPv6(0:0:0:0:0:0:0:0)");
                pxe
            })
            .document(
                &format!("{BOOT_OPTIONS}/0002"),
                option("0002", "HTTP IPv4 Network Adapter - B8:3F:D2:D7:F7:4A"),
            )
            .document(&format!("{BOOT_OPTIONS}/0003"), {
                // The OCP label omits its port MAC. Exercise the UEFI short
                // spelling here; real captured paths also use the typed form.
                let mut http = option("0003", "OCP Slot 10 Port 1 (HTTP(S) IPv6)");
                http["UefiDevicePath"] = json!("MAC(B83FD2D7F74A)/IPv6(0:0:0:0:0:0:0:0)/Dns(2001:db8::53)/Uri(http://boot.example.test/ipxe.efi)");
                http
            })
        };
        let expanded = |order: &[&str]| {
            json!({
                "@odata.id":"/redfish/v1/Systems",
                "@odata.type":"#ComputerSystemCollection.ComputerSystemCollection",
                "Name":"Systems", "Members":[{
                    "@odata.id":SYSTEM, "Id":"1", "Name":"Computer System",
                    "Boot":{"BootOrder":order,
                            "BootOptions":{"@odata.id":BOOT_OPTIONS}}
                }]
            })
        };
        // Collection says HTTPv6 is already first; the System says it is not.
        // The two eligible entries also differ in rank across those views.
        let bmc = inventory(&["Boot0001", "Boot0002", "Boot0003", "Boot0005"])
            .document(
                "/redfish/v1/Systems",
                expanded(&["Boot0005", "Boot0002", "Boot0001", "Boot0003"]),
            )
            .build()
            .await;
        let cx = bmc.cx().await;
        let nic = BootInterfaceSelector::Mac("B8:3F:D2:D7:F7:4A".parse().expect("MAC"));
        // A different NIC has no matching entry. Status must report drift
        // without swallowing transport errors or allowing a write to this port.
        let absent = BootInterfaceSelector::Mac("B8:3F:D2:D7:F7:4B".parse().expect("MAC"));
        assert!(
            !IloBootOrder
                .status_for_family(&cx, &absent, IpAddressFamily::Ipv6)
                .await
                .expect("boot options were readable")
                .boot_interface_first
        );
        assert!(matches!(
            IloBootOrder
                .configure_for_family(&cx, &absent, IpAddressFamily::Ipv6)
                .await,
            Err(PlatformError::MissingBootOption { .. })
        ));
        IloBootOrder
            .configure(&cx, &nic)
            .await
            .expect("configure succeeds");
        // An IPv6 PXE entry is already first in the fixture, but it cannot
        // fetch the HTTP bootstrap; select the IPv6 HTTP entry on this NIC.
        assert!(
            !IloBootOrder
                .status_for_family(&cx, &nic, IpAddressFamily::Ipv6)
                .await
                .expect("read boot order")
                .boot_interface_first
        );
        IloBootOrder
            .configure_for_family(&cx, &nic, IpAddressFamily::Ipv6)
            .await
            .expect("configure IPv6 HTTP");
        let writes: Vec<_> = bmc
            .writes()
            .iter()
            .map(|request| {
                (
                    path(request).to_string(),
                    request.headers["if-match"]
                        .to_str()
                        .expect("ASCII")
                        .to_string(),
                    body(request),
                )
            })
            .collect();
        assert_eq!(
            writes,
            [
                (
                    SYSTEM.to_string(),
                    "W/\"B01D9781\"".to_string(),
                    json!({"Boot": {"BootOrder": ["Boot0002", "Boot0001", "Boot0003", "Boot0005"]}}),
                ),
                (
                    SYSTEM.to_string(),
                    "W/\"B01D9781\"".to_string(),
                    json!({"Boot": {"BootOrder": ["Boot0003", "Boot0002", "Boot0001", "Boot0005"]}}),
                )
            ]
        );

        // Read the independently supplied post-reboot order with a fresh context;
        // do not treat the fixture's accepted PATCH as proof of observed readiness.
        let applied = ["Boot0003", "Boot0002", "Boot0001", "Boot0005"];
        // After the change the stale collection gives the opposite false
        // signal: the individual System is correct and needs no second PATCH.
        let restarted = inventory(&applied)
            .document(
                "/redfish/v1/Systems",
                expanded(&["Boot0002", "Boot0005", "Boot0001", "Boot0003"]),
            )
            .build()
            .await;
        let cx = restarted.cx().await;
        assert!(
            IloBootOrder
                .status_for_family(&cx, &nic, IpAddressFamily::Ipv6)
                .await
                .expect("post-reboot status")
                .boot_interface_first
        );
        IloBootOrder
            .configure_for_family(&cx, &nic, IpAddressFamily::Ipv6)
            .await
            .expect("the first option is already eligible");
        assert!(restarted.writes().is_empty(), "no redundant firmware PATCH");

        // A 412 is a rejected PATCH, not an unsent request or a successful write.
        let rejected = inventory(&["Boot0002", "Boot0003"])
            .respond(
                axum::http::Method::PATCH,
                SYSTEM,
                axum::http::StatusCode::PRECONDITION_FAILED,
                None,
            )
            .build()
            .await;
        assert!(matches!(
            IloBootOrder
                .configure_for_family(&rejected.cx().await, &nic, IpAddressFamily::Ipv6)
                .await,
            Err(PlatformError::Bmc { status: 412, .. })
        ));
        assert_eq!(rejected.writes().len(), 1);

        // Unlike a completed write with no job ID, an iLO refusal during POST
        // must not give the controller permission to restart the host.
        let busy = inventory(&["Boot0002", "Boot0003"])
            .respond(
                axum::http::Method::PATCH,
                SYSTEM,
                axum::http::StatusCode::BAD_REQUEST,
                Some(json!({"error": {"code": "iLO.0.10.ExtendedInfo",
                    "message": "See @Message.ExtendedInfo for more information.",
                    "@Message.ExtendedInfo": [{"MessageId": "iLO.2.0.UnableToModifyDuringSystemPOST"}]}})),
            )
            .build().await;
        assert!(matches!(
            IloBootOrder
                .configure_for_family(&busy.cx().await, &nic, IpAddressFamily::Ipv6)
                .await,
            Err(PlatformError::NotReady { .. })
        ));
        assert_eq!(busy.writes().len(), 1);

        for tag in [
            // Missing revision cannot authorize replacing the order.
            None,
            // Existence is weaker than one observed revision.
            Some("*"),
            // A list could accept a concurrent writer's newer revision.
            Some("\"older\", \"newer\""),
        ] {
            let mut system = json!({
                "@odata.id":SYSTEM, "Id":"1", "Name":"Computer System",
                "Boot":{"BootOrder":["Boot0002","Boot0003"], "BootOptions":{"@odata.id":BOOT_OPTIONS}}
            });
            if let Some(tag) = tag {
                system["@odata.etag"] = json!(tag);
            }
            let untagged = inventory(&[]).document(SYSTEM, system).build().await;
            assert!(
                matches!(
                    IloBootOrder.configure_for_family(&untagged.cx().await, &nic, IpAddressFamily::Ipv6).await,
                    Err(PlatformError::NotSent { source }) if matches!(*source, PlatformError::NotReady { .. })
                ),
                "{tag:?}"
            );
            assert!(untagged.writes().is_empty(), "{tag:?}");
        }

        // Ordinary IPv4 keeps the optional-tag compatibility path. Make IPv4
        // second so the assertion proves a write, not an already-correct no-op.
        let ipv4 = inventory(&[]).document(SYSTEM, json!({
            "@odata.id":SYSTEM, "Id":"1", "Name":"Computer System",
            "Boot":{"BootOrder":["Boot0003","Boot0002"], "BootOptions":{"@odata.id":BOOT_OPTIONS}}
        })).build().await;
        IloBootOrder
            .configure(&ipv4.cx().await, &nic)
            .await
            .expect("IPv4 write without a revision");
        let writes = ipv4.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            body(&writes[0]),
            json!({"Boot":{"BootOrder":["Boot0002","Boot0003"]}})
        );

        // A resource Id that happens to equal the listed reference is not a
        // firmware boot entry unless the option declares BootOptionReference.
        let mut unreferenced = option("Boot0003", "HTTP IPv6 Network Adapter - B8:3F:D2:D7:F7:4A");
        unreferenced["BootOptionReference"] = serde_json::Value::Null;
        let unreferenced = inventory(&["Boot0003"])
            .document(&format!("{BOOT_OPTIONS}/0003"), unreferenced)
            .build()
            .await;
        assert!(
            !IloBootOrder
                .status_for_family(&unreferenced.cx().await, &nic, IpAddressFamily::Ipv6)
                .await
                .expect("read option without a reference")
                .boot_interface_first
        );

        // Even with an eligible HTTP entry in inventory, an empty persistent
        // order cannot boot it. A writer must not insert an unlisted reference.
        let empty = inventory(&[]).build().await;
        let cx = empty.cx().await;
        assert!(
            !IloBootOrder
                .status_for_family(&cx, &nic, IpAddressFamily::Ipv6)
                .await
                .expect("read empty order")
                .boot_interface_first
        );
        assert!(matches!(
            IloBootOrder
                .configure_for_family(&cx, &nic, IpAddressFamily::Ipv6)
                .await,
            Err(PlatformError::MissingBootOption { .. })
        ));
        assert!(empty.writes().is_empty());

        // Only a successfully read, nonmatching inventory is ordinary drift.
        let failed = inventory(&applied)
            .respond(
                axum::http::Method::GET,
                BOOT_OPTIONS,
                axum::http::StatusCode::BAD_REQUEST,
                None,
            )
            .build()
            .await;
        let cx = failed.cx().await;
        IloBootOrder
            .status_for_family(&cx, &nic, IpAddressFamily::Ipv6)
            .await
            .expect_err("inventory errors must remain visible");
    }

    /// Disabled options are skipped, a non-empty `UefiDevicePath` is
    /// authoritative even when the display name omits the MAC (as on OCP
    /// ports), and a misleading display name cannot override a PXE or mixed
    /// device path.
    #[tokio::test]
    async fn http_option_skips_disabled_and_trusts_uefi_device_path() {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        const BOOT_OPTIONS: &str = "/redfish/v1/Systems/1/BootOptions";
        let mac = "B8:3F:D2:D7:F7:4A";
        let path_ok = "PciRoot(0x1)/MAC(B83FD2D7F74A)/IPv4(0.0.0.0)/Dns(192.0.2.53)/Uri()";
        let path_pxe = "PciRoot(0x1)/MAC(B83FD2D7F74A,0x1)/IPv4(0.0.0.0)";
        let path_mixed = format!("{path_ok},MAC(020000000002)/IPv4(0.0.0.0)");
        let bmc = Fixture::new("HPE", "", "1", "1")
            .document(
                SYSTEM,
                json!({
                    "@odata.id": SYSTEM, "Id": "1", "Name": "Computer System",
                    "Boot": {
                        "BootOrder": ["Boot0001", "Boot0002", "Boot0003", "Boot0004"],
                        "BootOptions": {"@odata.id": BOOT_OPTIONS},
                    },
                }),
            )
            .document(
                BOOT_OPTIONS,
                json!({
                    "@odata.id": BOOT_OPTIONS, "Name": "Boot Options",
                    "@odata.type": "#BootOptionCollection.BootOptionCollection",
                    "Members": [
                        {"@odata.id": format!("{BOOT_OPTIONS}/0001")},
                        {"@odata.id": format!("{BOOT_OPTIONS}/0002")},
                        {"@odata.id": format!("{BOOT_OPTIONS}/0003")},
                        {"@odata.id": format!("{BOOT_OPTIONS}/0004")},
                    ],
                }),
            )
            // Disabled option with matching path must be skipped.
            .document(
                &format!("{BOOT_OPTIONS}/0001"),
                json!({
                    "@odata.id": format!("{BOOT_OPTIONS}/0001"), "Id": "0001", "Name": "0001",
                    "BootOptionReference": "Boot0001",
                    "BootOptionEnabled": false,
                    "DisplayName": format!("HTTP IPv4 - {mac}"),
                    "UefiDevicePath": path_ok,
                }),
            )
            // Misleading HTTP display name with PXE device path must not match.
            .document(
                &format!("{BOOT_OPTIONS}/0002"),
                json!({
                    "@odata.id": format!("{BOOT_OPTIONS}/0002"), "Id": "0002", "Name": "0002",
                    "BootOptionReference": "Boot0002",
                    "BootOptionEnabled": true,
                    "DisplayName": format!("HTTP IPv4 - {mac}"),
                    "UefiDevicePath": path_pxe,
                }),
            )
            // Mixed HTTP + PXE composite device path must not match.
            .document(
                &format!("{BOOT_OPTIONS}/0003"),
                json!({
                    "@odata.id": format!("{BOOT_OPTIONS}/0003"), "Id": "0003", "Name": "0003",
                    "BootOptionReference": "Boot0003",
                    "BootOptionEnabled": true,
                    "DisplayName": format!("HTTP IPv4 - {mac}"),
                    "UefiDevicePath": path_mixed,
                }),
            )
            // OCP option whose display name omits MAC matches via UefiDevicePath.
            .document(
                &format!("{BOOT_OPTIONS}/0004"),
                json!({
                    "@odata.id": format!("{BOOT_OPTIONS}/0004"), "Id": "0004", "Name": "0004",
                    "BootOptionReference": "Boot0004",
                    "BootOptionEnabled": true,
                    "DisplayName": "OCP 3.0 Port 1",
                    "UefiDevicePath": path_ok,
                }),
            )
            .build()
            .await;
        let cx = bmc.cx().await;
        let selector = BootInterfaceSelector::Mac(mac.parse().expect("MAC"));

        assert_eq!(
            http_references(&cx, &selector, IpAddressFamily::Ipv4)
                .await
                .expect("HTTP option found"),
            HashSet::from(["Boot0004".to_owned()])
        );
    }

    #[test]
    fn category_entries_move_to_the_front_in_reverse_order() {
        let order = [
            "HD.EmbRAID.1-1",
            "NIC.Slot.1-1",
            "Generic.USB.1-1",
            "NIC.Slot.2-1",
        ]
        .map(str::to_string);
        assert_eq!(
            category_first(&order, "nic."),
            [
                "NIC.Slot.2-1",
                "NIC.Slot.1-1",
                "HD.EmbRAID.1-1",
                "Generic.USB.1-1"
            ]
        );
    }
}
