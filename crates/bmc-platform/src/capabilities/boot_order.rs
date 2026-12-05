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

use async_trait::async_trait;
use mac_address::MacAddress;
use nv_redfish::core::Bmc;
use nv_redfish::schema::computer_system::BootUpdate;
use serde::{Deserialize, Serialize};

use crate::{DriverOutcome, IpAddressFamily, OpCx, PlatformError};

/// iLO needs automatic IPv6 configuration and must retain both families'
/// boot entries. The selected NIC's BootOrder entry determines which boots.
pub const HPE_IPV6_BOOT_POLICY: [(&str, &str); 3] = [
    ("PrebootNetworkEnvPolicy", "Auto"),
    ("Ipv6ConfigPolicy", "Automatic"),
    ("HttpSupport", "Auto"),
];

/// The controller and Site Explorer must identify the same enabled HPE HTTP
/// option. OCP labels may omit the NIC; use the device path whenever present.
pub fn hpe_http_boot_option_matches<B: Bmc>(
    option: &nv_redfish::computer_system::BootOption<B>,
    mac: MacAddress,
    family: IpAddressFamily,
) -> bool {
    if option.enabled() == Some(false) {
        return false;
    }
    let mac = mac.to_string();
    if let Some(path) = option
        .uefi_device_path()
        .map(|p| *p.inner())
        .filter(|p| !p.is_empty())
    {
        return matches_http_boot_path(path, &mac.replace(':', ""), family);
    }
    let protocol = match family {
        IpAddressFamily::Ipv4 => "IPv4",
        IpAddressFamily::Ipv6 => "IPv6",
    };
    let name = option.display_name().map_or("", |name| *name.inner());
    let mut words = name.split(|c: char| !c.is_ascii_alphanumeric() && c != ':');
    words.clone().any(|w| w.eq_ignore_ascii_case("HTTP"))
        && words.clone().any(|w| w.eq_ignore_ascii_case(protocol))
        && words.any(|w| w.eq_ignore_ascii_case(&mac))
}

/// GB200/GB300 keep IPv4 boot. Match the installed firmware's path, or its
/// original MAC-based label when it has no path, in both status and writes.
pub fn gbx00_http_boot_option_matches<B: Bmc>(
    option: &nv_redfish::computer_system::BootOption<B>,
    mac: &str,
) -> bool {
    if option.enabled() == Some(false) {
        return false;
    }
    let mac = mac.replace([':', '-'], "");
    if mac.len() != 12 || !mac.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    if let Some(path) = option
        .uefi_device_path()
        .map(|path| *path.inner())
        .filter(|path| !path.is_empty())
    {
        matches_http_boot_path(path, &mac, IpAddressFamily::Ipv4)
    } else {
        option.display_name().is_some_and(|name| {
            name.inner()
                .starts_with(&format!("UEFI HTTPv4 (MAC:{})", mac.to_uppercase()))
        })
    }
}

/// Redfish moves a whole boot reference. Every UEFI path instance must end in HTTP
/// on the requested NIC and family, including when iLO lists fallback paths.
/// Keep this decision in sync with libredfish’s HPE matcher for legacy control.
fn matches_http_boot_path(path: &str, compact_mac: &str, family: IpAddressFamily) -> bool {
    let ip_node = match family {
        IpAddressFamily::Ipv4 => "IPv4",
        IpAddressFamily::Ipv6 => "IPv6",
    };
    let mut path = path;
    let mut after_uri = false;
    loop {
        let mut mac_matches = false;
        // Never use the previous instance's MAC or IP as evidence for this one.
        let (mut penultimate, mut previous) = ("", "");
        path = path.strip_prefix('/').unwrap_or(path);
        loop {
            let Some((name, fields, rest)) = take_uefi_node(path, after_uri) else {
                return false;
            };
            if name == "MAC" {
                // The optional interface type follows the complete MAC address.
                let mac = fields.split_once(',').map_or(fields, |(mac, _)| mac);
                if !mac.eq_ignore_ascii_case(compact_mac) {
                    return false;
                }
                mac_matches = true;
            }
            if let Some(next) = rest.strip_prefix('/') {
                if name == "Uri" {
                    return false;
                }
                (penultimate, previous) = (previous, name);
                path = next;
                continue;
            }
            // A hostname URI may have a DNS node between the IP and URI nodes.
            let address = if previous == "Dns" {
                penultimate
            } else {
                previous
            };
            if !mac_matches || name != "Uri" || address != ip_node {
                return false;
            }
            if rest.is_empty() {
                return true;
            }
            let Some(next_instance) = rest.strip_prefix(',') else {
                return false;
            };
            path = next_instance;
            after_uri = true;
            break;
        }
    }
}

/// Split a text node into its name, arguments and remaining path. A slash
/// separates nodes; a comma separates instances.
fn take_uefi_node(path: &str, after_uri: bool) -> Option<(&str, &str, &str)> {
    let (name, fields) = path.split_once('(')?;
    if name.is_empty() || name.contains(['/', ',', ')']) {
        return None;
    }
    // EDK II prints URI bytes verbatim. URL parentheses need not balance, so
    // never let one hide a possible node or instance separator. A literal
    // `),` or `)/` in a URL needs percent-encoding to distinguish it from one.
    // In particular, URL text that spells a second valid matching instance is
    // indistinguishable here from two genuine alternatives in firmware order.
    if name == "Uri" {
        return fields.match_indices(')').find_map(|(end, _)| {
            let rest = &fields[end + 1..];
            (rest.is_empty() || rest.starts_with([',', '/'])).then_some((
                name,
                &fields[..end],
                rest,
            ))
        });
    }
    let mut depth = 0usize;
    for (i, byte) in fields.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some((name, &fields[..i], &fields[i + 1..])),
            // Never swallow an instance boundary. After a URI, this apparent
            // vendor node could be URL text and a slash could start a real node.
            b')' if fields[i + 1..].starts_with(',')
                || (after_uri && fields[i + 1..].starts_with('/')) =>
            {
                return None;
            }
            b')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Identifies the host interface whose boot option should be first.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum BootInterfaceSelector {
    Mac(MacAddress),
    InterfaceId(String),
    Pair {
        mac_address: MacAddress,
        interface_id: String,
    },
}

/// Whether the boot order is configured for the selected interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BootOrderStatus {
    /// The selected interface's HTTP boot option is first in the boot order.
    pub boot_interface_first: bool,
    /// The disks remain in the boot order; `None` on platforms whose boot
    /// order setup does not manage disks.
    pub disk_enabled: Option<bool>,
    /// The other network boot options are disabled; `None` on platforms whose
    /// boot order setup leaves them alone.
    pub other_network_options_disabled: Option<bool>,
}

impl BootOrderStatus {
    /// True when the boot interface is first and no managed condition fails.
    pub const fn is_configured(self) -> bool {
        self.boot_interface_first
            && !matches!(self.disk_enabled, Some(false))
            && !matches!(self.other_network_options_disabled, Some(false))
    }
}

/// One-time boot override and persistent boot-order policy.
///
/// Operations without a family keep their platform's default. A driver must
/// opt in before the controller asks it to check or select IPv6 HTTP boot.
#[async_trait]
pub trait BootOrder<B: Bmc>: Send + Sync {
    /// Whether the selected driver can check and write a specific IPv6 HTTP option.
    fn supports_ipv6_http_boot_order(&self) -> bool {
        false
    }

    /// The driver every operation this driver does not implement delegates to.
    ///
    /// Vendor and model drivers return the capability's standard driver and
    /// implement only their deviations. The standard driver implements every
    /// operation and returns `self`.
    fn standard(&self) -> &dyn BootOrder<B>;

    /// Whether the selected host interface boots first.
    ///
    /// The interface may be a DPU, a DPU in NIC mode, or a conventional NIC.
    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        self.standard().status(cx, boot_interface_selector).await
    }

    /// Checks the HTTP option for this address family. An IPv4 status cannot
    /// establish that a host will boot on an IPv6-only network.
    async fn status_for_family(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<BootOrderStatus, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.status(cx, selector).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }

    /// Boots the override target once (`Once`) or from now on (`Continuous`).
    ///
    /// A `Continuous` network, HTTP or disk target with no mode or HTTP boot
    /// URI moves that device first in the persistent boot order on platforms
    /// that order boot devices rather than honor a continuous override. An
    /// HTTP boot URI pins where a UEFI HTTP boot loads from.
    async fn set_override(
        &self,
        cx: &OpCx<'_, B>,
        override_setting: &BootUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().set_override(cx, override_setting).await
    }

    /// Moves the selected host interface's HTTP boot option first in the
    /// persistent boot order.
    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().configure(cx, boot_interface_selector).await
    }

    /// Puts the HTTP option for this address family first, without falling
    /// back to a different family on an unsupported platform.
    async fn configure_for_family(
        &self,
        cx: &OpCx<'_, B>,
        selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<DriverOutcome, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.configure(cx, selector).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moving one Redfish reference selects every fallback in it. Match only
    /// homogeneous HTTP options; URL text cannot certify a different NIC.
    #[test]
    fn http_boot_does_not_combine_device_path_instances() {
        let own = "MAC(020000000001)/IPv6(::)";
        let foreign = "PciRoot(2)/MAC(020000000002,0x1)/IPv6(::)";
        let http = format!("{own}/Uri()");
        for (path, expected) in [
            // Each instance must be independently eligible in either order.
            (format!("{own},{foreign}/Uri()"), false),
            (format!("{http},{foreign}"), false),
            (
                format!("{http},{own}/Dns(::1)/Uri(http://boot/boot.efi)"),
                true,
            ),
            // URL punctuation can look like the start of a second instance.
            (format!("{own}/Uri(http://boot/(a)/image.efi)"), false),
            (format!("{own}/Uri(http://boot/%28a%29/image.efi)"), true),
        ] {
            assert_eq!(
                matches_http_boot_path(&path, "020000000001", IpAddressFamily::Ipv6),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn boot_order_is_configured_unless_a_managed_check_fails() {
        let status = |first, disk, network| BootOrderStatus {
            boot_interface_first: first,
            disk_enabled: disk,
            other_network_options_disabled: network,
        };
        let cases = [
            (status(true, Some(true), Some(true)), true),
            (status(true, None, None), true),
            (status(false, None, None), false),
            (status(true, Some(false), None), false),
            (status(true, None, Some(false)), false),
        ];

        for (status, expected) in cases {
            assert_eq!(status.is_configured(), expected, "{status:?}");
        }
    }
}
