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
use nv_redfish::core::{Bmc, EntityTypeRef as _, ODataETag, ODataId};
use nv_redfish::schema::computer_system::BootUpdate;
use serde::{Deserialize, Serialize};

use crate::{DriverOutcome, FixedBiosSettings, IpAddressFamily, OpCx, PlatformError};

/// iLO needs automatic IPv6 configuration and must retain both families'
/// boot entries. The selected NIC's BootOrder entry determines which boots.
pub const HPE_IPV6_BOOT_POLICY: [(&str, &str); 3] = [
    ("PrebootNetworkEnvPolicy", "Auto"),
    ("Ipv6ConfigPolicy", "Automatic"),
    ("HttpSupport", "Auto"),
];

/// The iLO System's persistent order and the revision that protects a change to it.
pub struct HpeBootOrder {
    /// The reported persistent references; absence is distinct from an empty order in inventory.
    pub entries: Option<Vec<String>>,
    /// The reported tag; mutation callers must validate that it is one exact
    /// revision before using it. Read-only verification does not require a tag.
    pub etag: Option<ODataETag>,
}

impl HpeBootOrder {
    /// Read the individual System for both verification and mutation. An expanded
    /// collection member can lag that resource even when the collection GET succeeds.
    pub async fn read<B: Bmc>(
        root: &nv_redfish::ServiceRoot<B>,
        id: &ODataId,
    ) -> Result<Self, nv_redfish::Error<B>> {
        let system: std::sync::Arc<nv_redfish::schema::computer_system::ComputerSystem> =
            root.compat().get(id).await?;
        Ok(Self {
            entries: system
                .boot
                .as_ref()
                .and_then(|boot| boot.boot_order.as_ref()?.as_ref())
                .cloned(),
            etag: system.etag().cloned(),
        })
    }
}

/// The controller and Site Explorer must identify the same enabled HPE HTTP
/// option. OCP labels may omit the NIC; use the device path whenever present.
pub fn hpe_http_boot_option_matches<B: Bmc>(
    option: &nv_redfish::computer_system::BootOption<B>,
    mac: MacAddress,
    family: IpAddressFamily,
) -> bool {
    // iLO orders BootOptionReference, not the resource Id. A matching name
    // alone cannot identify a bootable entry if the reference is missing.
    if option.enabled() == Some(false)
        || option
            .raw()
            .boot_option_reference
            .as_deref()
            .is_none_or(str::is_empty)
    {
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
    // libredfish checks GBx00 boot order without checking BootOptionEnabled.
    // TODO(https://github.com/dsx-ai-factory/infra-controller/issues/10076):
    // Handle disabled IPv4 options in both backends together.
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

    /// The BIOS attributes this driver writes itself; the default is empty.
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::default()
    }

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
    /// A driver redirecting `status` here must override this method as well;
    /// its default IPv4 implementation calls `status`.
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
    /// A driver redirecting `configure` here must also override this method;
    /// the default IPv4 path delegates back to `configure`.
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

    /// IPv4 keeps rejecting mixed references when both families share the matcher.
    #[test]
    fn http_ipv4_device_path_requires_every_instance_to_match_nic_and_protocol() {
        let mac = "020000000001";
        let http = "MAC(020000000001,0x1)/IPv4(0.0.0.0)/Uri()";
        let dns =
            "/MAC(020000000001)/IPv4(0.0.0.0)/Dns(192.0.2.53)/Uri(http://boot.example/a,b/(c).efi)";
        let open = "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://boot.example/a()";
        let other_close = "MAC(020000000002)/IPv4(0.0.0.0)/Uri(http://boot.example/b))";
        let pxe = "MAC(020000000001)/IPv4(0.0.0.0)";
        let other_port = "MAC(020000000002,0x1)/IPv4(0.0.0.0)/Uri()";
        let ipv6 = "MAC(020000000001,0x1)/IPv6(::)/Uri()";
        for (scenario, path, expected) in [
            ("standard path with interface type", http, true),
            ("MAC without interface type and DNS node", dns, true),
            (
                "composite matching instances",
                &format!("{http},{dns},{open}"),
                true,
            ),
            (
                "unpaired close paren in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/b))",
                true,
            ),
            (
                "percent-encoded right paren in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/(a%29,b/c)",
                true,
            ),
            (
                "unencoded ), in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/(a),b/c)",
                false,
            ),
            (
                "unpaired parens across foreign instance",
                &format!("{open},{other_close}"),
                false,
            ),
            ("mixed HTTP and PXE", &format!("{http},{pxe}"), false),
            ("mixed NICs", &format!("{http},{other_port}"), false),
            ("mixed families", &format!("{http},{ipv6}"), false),
            (
                "nonterminal URI",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri()/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            (
                "conflicting MAC nodes",
                "MAC(020000000002)/MAC(020000000001)/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            (
                "wrong length MAC",
                "MAC(02000000000100)/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            ("trailing empty instance", &format!("{http},"), false),
        ] {
            assert_eq!(
                matches_http_boot_path(path, mac, IpAddressFamily::Ipv4),
                expected,
                "{scenario}: {path}"
            );
        }
    }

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
