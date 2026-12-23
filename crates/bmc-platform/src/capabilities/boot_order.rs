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

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use mac_address::MacAddress;
use nv_redfish::ServiceRoot;
use nv_redfish::computer_system::{BootOption, BootOptionReference};
use nv_redfish::core::{Bmc, EntityTypeRef as _, ODataETag, ODataId};
use nv_redfish::schema::boot_option::BootOption as BootOptionSchema;
use nv_redfish::schema::computer_system::{BootUpdate, ComputerSystem as ComputerSystemSchema};
use serde::{Deserialize, Serialize};

use crate::{DriverOutcome, FixedBiosSettings, IpAddressFamily, OpCx, PlatformError};

/// The individual iLO System's persistent order and its optional write revision.
pub struct HpeBootOrder {
    /// Raw `BootOptionReference` values in firmware priority order. `None`
    /// means BootOrder was absent or null; `Some([])` is an explicitly empty order.
    pub entries: Option<Vec<String>>,
    /// Revision from the same individual System read. It is optional because
    /// the IPv4 writer permits firmware without an ETag.
    pub etag: Option<ODataETag>,
}

impl HpeBootOrder {
    /// Read the individual resource: an expanded collection member can lag
    /// behind it and must not determine which option is first.
    /// Transport and schema errors are returned rather than treated as an empty order.
    pub async fn read<B: Bmc>(
        root: &ServiceRoot<B>,
        id: &ODataId,
    ) -> Result<Self, nv_redfish::Error<B>> {
        let system: Arc<ComputerSystemSchema> = root.compat().get(id).await?;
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

/// Match an HPE IPv4 HTTP option with a nonempty explicit firmware reference.
/// An explicit disabled flag rejects it; an omitted flag does not. A nonempty
/// device path is authoritative because OCP labels can omit the NIC. Only an
/// absent or empty path permits the HTTP/IPv4/colon-separated-MAC name fallback.
pub fn hpe_http_boot_option_matches<B: Bmc>(option: &BootOption<B>, mac: MacAddress) -> bool {
    // iLO's order contains BootOptionReference, never the resource Id fallback.
    if option.enabled() == Some(false)
        || option
            .raw()
            .boot_option_reference
            .as_deref()
            .is_none_or(str::is_empty)
    {
        return false;
    }
    if let Some(path) = option
        .uefi_device_path()
        .map(|path| *path.inner())
        .filter(|path| !path.is_empty())
    {
        return matches_http_ipv4_device_path(path, mac);
    }
    let mac = mac.to_string();
    let name = option.display_name().map_or("", |name| *name.inner());
    let mut words = name.split(|c: char| !c.is_ascii_alphanumeric() && c != ':');
    words.clone().any(|word| word.eq_ignore_ascii_case("HTTP"))
        && words.clone().any(|word| word.eq_ignore_ascii_case("IPv4"))
        && words.any(|word| word.eq_ignore_ascii_case(&mac))
}

/// Match GB200/GB300 IPv4 HTTP paths for the selected NIC. Only an absent or
/// empty path permits the `UEFI HTTPv4 (MAC:<compact MAC>)` name prefix.
/// Disabled options remain eligible: enabling them is a separate policy in
/// <https://github.com/dsx-ai-factory/infra-controller/issues/10076>.
pub fn gbx00_http_boot_option_matches<B: Bmc>(option: &BootOption<B>, mac: MacAddress) -> bool {
    if let Some(path) = option
        .uefi_device_path()
        .map(|path| *path.inner())
        .filter(|path| !path.is_empty())
    {
        return matches_http_ipv4_device_path(path, mac);
    }
    let compact_mac = mac.to_string().replace(':', "");
    option.display_name().is_some_and(|name| {
        name.inner()
            .starts_with(&format!("UEFI HTTPv4 (MAC:{compact_mac})"))
    })
}

/// Resolve a complete GBx00 boot order, accepting its resource-Id and
/// `: description` aliases. Explicit firmware references take precedence over
/// colliding resource Ids so collection order cannot change the selected NIC.
/// An unresolved entry is not ready, including during firmware enumeration.
pub fn gbx00_ordered_boot_options<'a, B: Bmc>(
    order: &[String],
    options: &'a [BootOption<B>],
) -> Result<Vec<&'a BootOption<B>>, PlatformError> {
    order
        .iter()
        .map(|entry| {
            named_option(entry, options).ok_or_else(|| PlatformError::NotReady {
                message: format!("BootOrder lists {entry}, which is not a boot option yet"),
            })
        })
        .collect()
}

/// The boot option a `BootOrder` entry names: by `BootOptionReference` first,
/// so a colliding resource id cannot win, then by resource id, ignoring a
/// `: description` suffix some firmware appends.
fn named_option<'a, B: Bmc>(
    entry: &str,
    options: &'a [BootOption<B>],
) -> Option<&'a BootOption<B>> {
    let reference = entry.split_once(": ").map_or(entry, |(id, _)| id);
    options
        .iter()
        .find(|option| option.raw().boot_option_reference.as_deref() == Some(reference))
        .or_else(|| options.iter().find(|option| option.raw().id == reference))
}

/// Whether `path` describes a UEFI HTTP IPv4 boot option targeting `mac`.
///
/// Redfish selects the whole `BootOption` reference, so every comma-separated
/// device-path instance must identify `mac` by its complete MAC and end with
/// an `IPv4(...)` node, an optional `Dns(...)` node, and a terminal `Uri(...)`
/// node. Empty, malformed or nonmatching paths return `false`; option eligibility
/// and display-name fallbacks remain the caller's policy.
pub fn matches_http_ipv4_device_path(mut path: &str, mac: MacAddress) -> bool {
    let expected_mac = mac.to_string().replace(':', "");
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
                let node_mac = fields.split_once(',').map_or(fields, |(addr, _)| addr);
                if !node_mac.eq_ignore_ascii_case(&expected_mac) {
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
            if !mac_matches || name != "Uri" || address != "IPv4" {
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

/// Splits a UEFI device-path text node into `(name, fields, rest)`. A slash
/// separates nodes; a comma separates instances.
fn take_uefi_node(path: &str, after_uri: bool) -> Option<(&str, &str, &str)> {
    let (name, fields) = path.split_once('(')?;
    if name.is_empty() || name.contains(['/', ',', ')']) {
        return None;
    }
    // EDK II prints URI bytes verbatim. URL parentheses need not balance, so
    // never let one hide a possible node or instance separator. A literal
    // `),` or `)/` in a URL needs percent-encoding to distinguish it from one.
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
    /// The platform's boot option for the selected host interface is first.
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

/// A host's persistent boot order as its BMC reports it now.
#[derive(Clone, Debug, Default)]
pub struct CurrentBootOrder {
    /// The system's `Boot.BootOrder`, in order.
    pub entries: Vec<BootOrderEntry>,
    /// The OEM boot orders the platform keeps beside it, as reported.
    pub oem: Vec<OemBootOrder>,
}

/// One `Boot.BootOrder` entry.
#[derive(Clone, Debug)]
pub struct BootOrderEntry {
    /// The entry as the BMC reports it.
    pub reference: BootOptionReference<String>,
    /// The boot option the entry names; `None` when the BMC lists none.
    pub option: Option<Arc<BootOptionSchema>>,
}

impl BootOrderEntry {
    /// Resolves each entry of `order` to the boot option it names, as
    /// [`gbx00_ordered_boot_options`] does.
    pub fn resolve<B: Bmc>(order: &[String], options: &[BootOption<B>]) -> Vec<Self> {
        order
            .iter()
            .map(|entry| Self {
                reference: BootOptionReference::new(entry.clone()),
                option: named_option(entry, options).map(BootOption::raw),
            })
            .collect()
    }
}

/// `Boot0001 (UEFI HTTPv4, id=0001, enabled, path=…)`, or the entry alone
/// when it names no listed boot option.
impl fmt::Display for BootOrderEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(option) = &self.option else {
            return write!(f, "{} (not a listed boot option)", self.reference);
        };
        let enabled = match option.boot_option_enabled.flatten() {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "unknown",
        };
        write!(
            f,
            "{} ({}, id={}, {enabled}, path={})",
            self.reference,
            option
                .display_name
                .as_ref()
                .and_then(Option::as_deref)
                .unwrap_or("N/A"),
            option.id,
            option
                .uefi_device_path
                .as_ref()
                .and_then(Option::as_deref)
                .unwrap_or("N/A"),
        )
    }
}

/// An OEM boot order, such as Lenovo's general boot order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OemBootOrder {
    /// Which of the platform's OEM orders this is.
    pub name: String,
    pub entries: Vec<String>,
}

/// `General: Network, Hard Disk`.
impl fmt::Display for OemBootOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.entries.join(", "))
    }
}

/// One-time boot override and persistent boot-order policy.
///
/// IPv4 requests use the selected driver's persistent boot policy for the host
/// interface. Checking or configuring boot order for IPv6 requires an override.
#[async_trait]
pub trait BootOrder<B: Bmc>: Send + Sync {
    /// Vendor and model drivers return the standard Redfish driver to inherit
    /// its behavior. That driver returns `self` and implements each operation
    /// whose default calls [`Self::standard`].
    fn standard(&self) -> &dyn BootOrder<B>;

    /// The BIOS attributes this driver writes itself; the default is empty.
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::default()
    }

    /// Whether the platform's boot option for the selected host interface is first.
    ///
    /// The interface may be a DPU, a DPU in NIC mode, or a conventional NIC.
    async fn status(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        self.standard().status(cx, boot_interface_selector).await
    }

    /// Checks persistent boot order for the requested family. The default
    /// delegates IPv4 to [`Self::status`] without an additional protocol check
    /// and reports IPv6 as unsupported.
    async fn status_for_family(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<BootOrderStatus, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.status(cx, boot_interface_selector).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }

    /// The host's persistent boot order as the BMC reports it now, with the
    /// OEM boot orders the platform keeps beside it.
    async fn current(&self, cx: &OpCx<'_, B>) -> Result<CurrentBootOrder, PlatformError> {
        self.standard().current(cx).await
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

    /// Moves the platform's boot option for the selected host interface first
    /// in the persistent boot order.
    async fn configure(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().configure(cx, boot_interface_selector).await
    }

    /// Configures persistent boot order for the requested family. The default
    /// delegates IPv4 to [`Self::configure`] without an additional protocol
    /// check and rejects IPv6 without writing. A completed request does not
    /// prove the order changed; verify it with [`Self::status_for_family`].
    async fn configure_for_family(
        &self,
        cx: &OpCx<'_, B>,
        boot_interface_selector: &BootInterfaceSelector,
        family: IpAddressFamily,
    ) -> Result<DriverOutcome, PlatformError> {
        match family {
            IpAddressFamily::Ipv4 => self.configure(cx, boot_interface_selector).await,
            IpAddressFamily::Ipv6 => Err(PlatformError::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};

    use super::*;

    /// One firmware reference can name multiple path instances. Every instance
    /// must identify this NIC and HTTP IPv4, without borrowing a previous MAC.
    #[test]
    fn http_ipv4_device_path_requires_every_instance_to_match_nic_and_protocol() {
        let mac: MacAddress = "02:00:00:00:00:01".parse().expect("valid MAC");
        let http = "MAC(020000000001,0x1)/IPv4(0.0.0.0)/Uri()";
        let dns =
            "/MAC(020000000001)/IPv4(0.0.0.0)/Dns(192.0.2.53)/Uri(http://boot.example/a,b/(c).efi)";
        let open = "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://boot.example/a()";
        let other_close = "MAC(020000000002)/IPv4(0.0.0.0)/Uri(http://boot.example/b))";
        let pxe = "MAC(020000000001)/IPv4(0.0.0.0)";
        let other_port = "MAC(020000000002,0x1)/IPv4(0.0.0.0)/Uri()";
        let ipv6 = "MAC(020000000001,0x1)/IPv6(::)/Uri()";
        check_values([
            // Interface type is optional and does not change the selected NIC.
            ("standard path with interface type", http, true),
            // DNS and nonempty URI contents are legal HTTP boot paths.
            ("MAC without interface type and DNS node", dns, true),
            // Commas inside structured nodes are not instance separators.
            ("PCI and IPv4 fields", "PciRoot(0x0)/Pci(0x1,0x0)/MAC(020000000001)/IPv4(192.0.2.1,UDP,Static,192.0.2.2)/Uri()", true),
            // Each of several valid instances must independently match.
            (
                "composite matching instances",
                &format!("{http},{dns},{open}"),
                true,
            ),
            // URI text is opaque; parentheses inside it need not balance.
            (
                "unpaired close paren in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/b))",
                true,
            ),
            // Encoded delimiters cannot be mistaken for a new path instance.
            (
                "percent-encoded right paren in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/(a%29,b/c)",
                true,
            ),
            // A raw delimiter cannot hide an unsupported suffix.
            (
                "unencoded ), in URL",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri(http://h/(a),b/c)",
                false,
            ),
            // Unbalanced URI text cannot swallow a foreign NIC instance.
            (
                "unpaired parens across foreign instance",
                &format!("{open},{other_close}"),
                false,
            ),
            // A later instance cannot inherit the first instance's MAC evidence.
            ("missing MAC in later instance", &format!("{http},IPv4(0.0.0.0)/Uri()"), false),
            // Every instance must be HTTP, not merely the first one.
            ("mixed HTTP and PXE", &format!("{http},{pxe}"), false),
            // All instances must target the selected NIC.
            ("mixed NICs", &format!("{http},{other_port}"), false),
            // A reference containing IPv6 is not an IPv4-only match.
            ("mixed families", &format!("{http},{ipv6}"), false),
            // URI must terminate its instance, not hide later nodes.
            (
                "nonterminal URI",
                "MAC(020000000001)/IPv4(0.0.0.0)/Uri()/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            // Reject contradictory MAC nodes rather than trusting the last one.
            (
                "conflicting MAC nodes",
                "MAC(020000000002)/MAC(020000000001)/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            // A prefix match would accept a different-length address.
            (
                "wrong length MAC",
                "MAC(02000000000100)/IPv4(0.0.0.0)/Uri()",
                false,
            ),
            // Empty instances are incomplete input, not an ignorable suffix.
            ("trailing empty instance", &format!("{http},"), false),
        ].into_iter().map(|(scenario, input, expect)| Check { scenario, input, expect }),
            |path| matches_http_ipv4_device_path(path, mac));
    }

    /// Log and validator output: a resolved entry with its option's name, id,
    /// enablement and path, falling back to `N/A` and `unknown`; an unresolved
    /// entry alone.
    #[test]
    fn boot_order_entries_display_the_option_they_name() {
        let entry = |option: Option<serde_json::Value>| BootOrderEntry {
            reference: BootOptionReference::new("Boot0001".to_string()),
            option: option
                .map(|option| Arc::new(serde_json::from_value(option).expect("boot option"))),
        };
        let option = |extra: serde_json::Value| {
            let mut option = serde_json::json!({
                "@odata.id": "/redfish/v1/Systems/1/BootOptions/0001", "Id": "0001", "Name": "0001", "BootOptionReference": "Boot0001",
            });
            option
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            Some(option)
        };
        check_values(
            [
                (
                    "a listed option",
                    entry(option(serde_json::json!({
                        "DisplayName": "UEFI HTTPv4", "BootOptionEnabled": true,
                        "UefiDevicePath": "MAC(020000000001)/IPv4(0.0.0.0)/Uri()",
                    }))),
                    "Boot0001 (UEFI HTTPv4, id=0001, enabled, path=MAC(020000000001)/IPv4(0.0.0.0)/Uri())",
                ),
                (
                    "an option reporting no details",
                    entry(option(serde_json::json!({}))),
                    "Boot0001 (N/A, id=0001, unknown, path=N/A)",
                ),
                (
                    "no listed option",
                    entry(None),
                    "Boot0001 (not a listed boot option)",
                ),
            ]
            .into_iter()
            .map(|(scenario, input, expect)| Check { scenario, input, expect: expect.to_string() }),
            |entry| entry.to_string(),
        );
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
