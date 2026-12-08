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
use std::ffi::CString;
use std::fmt::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6};
use std::time::Duration;

use carbide_dhcp_common::{MachineArchitecture, VendorClass};
use carbide_instrument::Instrumentation;
use rpc::forge::DhcpRecord;
use tokio::net::UdpSocket;

use crate::errors::DhcpError;
use crate::metrics::{
    DhcpInterfaceBindFailed, DhcpSocketSetupFailed, SocketSetupNextAction, SocketSetupOperation,
};

const SOCKET_SETUP_ATTEMPTS: i32 = 10;
const INTERFACE_BIND_ATTEMPTS: i32 = 10;
const DHCPV6_LINK_SCOPED_GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);
const DHCPV6_SITE_SCOPED_GROUP: Ipv6Addr = Ipv6Addr::new(0xff05, 0, 0, 0, 0, 0, 1, 3);

fn open_configured_socket(
    listen_address: core::net::SocketAddrV4,
) -> Result<socket2::Socket, (SocketSetupOperation, std::io::Error)> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .map_err(|error| (SocketSetupOperation::Create, error))?;

    socket
        .set_reuse_address(true)
        .map_err(|error| (SocketSetupOperation::ReuseAddress, error))?;
    socket
        .set_nonblocking(true)
        .map_err(|error| (SocketSetupOperation::SetNonblocking, error))?;
    socket
        .bind(&listen_address.into())
        .map_err(|error| (SocketSetupOperation::BindAddress, error))?;
    // SO_BROADCAST permits sends to broadcast addresses; receiving does not require it.
    socket
        .set_broadcast(true)
        .map_err(|error| (SocketSetupOperation::SetBroadcast, error))?;

    Ok(socket)
}

fn socket_setup_next_action(retry: i32) -> SocketSetupNextAction {
    if retry + 1 == SOCKET_SETUP_ATTEMPTS {
        SocketSetupNextAction::Return
    } else {
        SocketSetupNextAction::Retry
    }
}

fn interface_bind_next_action(retries_left: i32) -> SocketSetupNextAction {
    if retries_left == 0 {
        SocketSetupNextAction::Return
    } else {
        SocketSetupNextAction::Retry
    }
}

/// Select the multicast groups required by one DHCPv6 listener policy.
fn dhcp_v6_multicast_groups(join_site_scoped_group: bool) -> impl Iterator<Item = Ipv6Addr> {
    [
        Some(DHCPV6_LINK_SCOPED_GROUP),
        join_site_scoped_group.then_some(DHCPV6_SITE_SCOPED_GROUP),
    ]
    .into_iter()
    .flatten()
}

pub(super) fn u8_to_mac(data: &[u8]) -> String {
    let mut mac = String::new();
    for (index, byte) in data.iter().enumerate() {
        if index > 0 {
            mac.push(':');
        }
        write!(mac, "{byte:02x}").expect("writing to a String cannot fail");
    }
    mac
}

pub(super) fn u8_to_hex_string(data: &[u8]) -> Result<String, DhcpError> {
    Ok(std::str::from_utf8(data)?.to_string())
}

pub(super) fn machine_get_filename(
    dhcp_response: &DhcpRecord,
    vendor_class: &VendorClass,
    provisioning_server: Ipv4Addr,
    nico_pxe_service_url: Option<&str>,
) -> Vec<u8> {
    // If the API sent us the URL we should boot from, just use it.
    let url = if let Some(url) = &dhcp_response.booturl {
        url.to_string()
    } else {
        if !vendor_class.is_netboot() {
            return vec![];
        }

        let VendorClass { arch, .. } = vendor_class;
        let boot_path = match arch {
            MachineArchitecture::EfiX64 => "/public/blobs/internal/x86_64/ipxe.efi",
            MachineArchitecture::Arm64 => "/public/blobs/internal/aarch64/ipxe.efi",
            MachineArchitecture::BiosX86 => {
                tracing::warn!(
                    "Matched an HTTP client on a Legacy BIOS client, cannot provide HTTP boot URL"
                );
                return vec![];
            }
            MachineArchitecture::Unknown => {
                tracing::warn!("Matched an unknown architecture, cannot provide HTTP boot URL",);
                return vec![];
            }
        };

        // Keep option 67 in one fragment because iPXE reads only the first fragment.
        let base_url = if let Some(url) = nico_pxe_service_url
            .map(|url| url.trim_end_matches('/'))
            .filter(|url| !url.is_empty())
            .filter(|url| url.len() + boot_path.len() <= usize::from(u8::MAX))
        {
            url.to_owned()
        } else {
            format!("http://{provisioning_server}:8080")
        };
        format!("{base_url}{boot_path}")
    };

    url.into_bytes().to_vec()
}

/// Creates a configured IPv4 UDP socket, returning the terminal setup error so listeners can drain
/// accepted packet tasks before exiting.
/// Opens an IPv4 listener and records setup failures through the supplied instrumentation.
pub async fn get_socket(
    listen_address: core::net::SocketAddrV4,
    interface: String,
    instrumentation: &Instrumentation,
) -> Result<UdpSocket, DhcpError> {
    let mut retry = 0;
    loop {
        // Create a socket2 socket because std and Tokio sockets do not expose
        // the options that must be set before binding.
        let socket = match open_configured_socket(listen_address) {
            Ok(socket) => socket,
            Err((operation, error)) => {
                let next_action = socket_setup_next_action(retry);
                instrumentation.emit(DhcpSocketSetupFailed::new(
                    operation,
                    next_action,
                    retry,
                    error.to_string(),
                ));
                if next_action == SocketSetupNextAction::Return {
                    return Err(error.into());
                }
                retry += 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };

        let mut retries_left = INTERFACE_BIND_ATTEMPTS;
        while retries_left > 0 {
            let Err(error) = socket.bind_device(Some(interface.as_bytes())) else {
                break;
            };
            retries_left -= 1;
            let next_action = interface_bind_next_action(retries_left);
            instrumentation.emit(DhcpInterfaceBindFailed::new(
                next_action,
                interface.clone(),
                retries_left,
                error.to_string(),
            ));
            if next_action == SocketSetupNextAction::Return {
                return Err(error.into());
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }

        // Now create tokio UDPSocket from socket2, which has all needed advanced options set.
        return UdpSocket::from_std(socket.into()).map_err(Into::into);
    }
}

const DHCPV6_SOCKET_SETUP_ATTEMPTS: usize = 10;
const DHCPV6_SOCKET_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Create a DHCPv6 socket, retrying boundedly while its interface becomes ready.
///
/// Every socket joins the link-scoped client/relay/server group. When
/// `join_site_scoped_group` is true, it also joins the site-scoped server group
/// used by relay agents.
pub async fn get_socket_v6(
    listen_address: SocketAddrV6,
    interface: &str,
    join_site_scoped_group: bool,
) -> Result<UdpSocket, DhcpError> {
    let mut attempts_remaining = DHCPV6_SOCKET_SETUP_ATTEMPTS;
    loop {
        match open_socket_v6(listen_address, interface, join_site_scoped_group) {
            Ok(socket) => return Ok(socket),
            Err(error) => {
                attempts_remaining -= 1;
                if attempts_remaining == 0 {
                    return Err(error);
                }

                // Interface creation and multicast readiness can race server startup.
                tracing::warn!(
                    interface_name = interface,
                    attempts_remaining,
                    error = %error,
                    "DHCPv6 socket setup failed, retrying"
                );
                tokio::time::sleep(DHCPV6_SOCKET_RETRY_DELAY).await;
            }
        }
    }
}

/// Perform one DHCPv6 socket setup attempt for the selected interface.
fn open_socket_v6(
    listen_address: SocketAddrV6,
    interface: &str,
    join_site_scoped_group: bool,
) -> Result<UdpSocket, DhcpError> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_reuse_address(true)?;
    socket.set_only_v6(true)?;
    socket.set_nonblocking(true)?;
    socket.bind_device(Some(interface.as_bytes()))?;

    // SO_BINDTODEVICE scopes this wildcard listener to the selected interface.
    // The interface index below selects the same interface for multicast.
    let interface_index = if_index_for(interface)?;
    let listen_address = SocketAddrV6::new(
        *listen_address.ip(),
        listen_address.port(),
        listen_address.flowinfo(),
        interface_index,
    );
    socket.bind(&listen_address.into())?;

    // Controller-mode relays may discover servers through the site-scoped
    // All_DHCP_Servers group. DPU listeners deliberately remain link-local.
    for group in dhcp_v6_multicast_groups(join_site_scoped_group) {
        socket.join_multicast_v6(&group, interface_index)?;
    }

    Ok(UdpSocket::from_std(socket.into())?)
}

/// Resolve a Linux interface name to the scope index required by IPv6 sockets.
fn if_index_for(interface: &str) -> Result<u32, DhcpError> {
    let interface = CString::new(interface)
        .map_err(|_| DhcpError::InvalidInput("interface name contains a NUL byte".to_string()))?;

    // SAFETY: CString guarantees a valid NUL-terminated pointer for the duration
    // of the call, and if_nametoindex does not retain it.
    let interface_index = unsafe { libc::if_nametoindex(interface.as_ptr()) };
    if interface_index == 0 {
        Err(std::io::Error::last_os_error().into())
    } else {
        Ok(interface_index)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn http_boot_filename() {
        let service_url = Some("https://PXE.example:8443///");
        let ipv4_filename = "http://192.0.2.10:8080/public/blobs/internal/x86_64/ipxe.efi";
        value_scenarios!(run = |(client, booturl, service_url): (&str, Option<&str>, Option<&str>)| {
            let record = DhcpRecord {
                booturl: booturl.map(str::to_string),
                ..Default::default()
            };
            let filename = machine_get_filename(
                &record,
                &client.parse().unwrap(),
                Ipv4Addr::new(192, 0, 2, 10),
                service_url,
            );
            String::from_utf8(filename).unwrap()
        };
            "explicit boot URL takes precedence" {
                ("HTTPClient::7::", Some("http://image.example/boot.efi?variant=custom/"), service_url)
                    => "http://image.example/boot.efi?variant=custom/".to_string(),
            }
            "service URL supplies the firmware base" {
                ("HTTPClient::7::", None, service_url)
                    => "https://PXE.example:8443/public/blobs/internal/x86_64/ipxe.efi".to_string(),
                ("HTTPClient::19::", None, Some("http://pxe.example:9090"))
                    => "http://pxe.example:9090/public/blobs/internal/aarch64/ipxe.efi".to_string(),
            }
            "absent or empty service URL after trimming uses provisioning IPv4" {
                ("HTTPClient::7::", None, None) => ipv4_filename.to_string(),
                ("HTTPClient::7::", None, Some("")) => ipv4_filename.to_string(),
                ("HTTPClient::7::", None, Some("///")) => ipv4_filename.to_string(),
            }
            "ineligible clients get no filename" {
                ("PXEClient::7::", None, service_url) => String::new(),
                ("HTTPClient::0::", None, service_url) => String::new(),
            }
        );
    }

    #[test]
    fn u8_to_mac_zero_pads_octets() {
        value_scenarios!(u8_to_mac:
            "empty and arbitrary-length slices preserve the byte sequence" {
                &[][..] => "".to_string(),
                &[0x00, 0x0a, 0xff][..] => "00:0a:ff".to_string(),
                &[0x00, 0x00, 0x5e, 0x00, 0x53, 0x01][..] => "00:00:5e:00:53:01".to_string(),
            }
        );
    }

    /// Verifies retry helpers return after bounded exhaustion; emitted metrics separately retain
    /// the historical `panic` compatibility label.
    #[test]
    fn socket_setup_failures_report_whether_the_next_step_retries_or_returns() {
        value_scenarios!(socket_setup_next_action:
            "another socket attempt follows" {
                // The first failure retains the complete outer retry budget.
                0 => SocketSetupNextAction::Retry,
                // The penultimate failure still permits the final socket attempt.
                8 => SocketSetupNextAction::Retry,
            }

            "the outer retry budget is exhausted" {
                // The final failure returns control so the listener can drain packet tasks.
                9 => SocketSetupNextAction::Return,
            }
        );

        value_scenarios!(interface_bind_next_action:
            "another interface bind follows" {
                // The first device-bind failure retains the remaining attempts.
                9 => SocketSetupNextAction::Retry,
                // One remaining attempt still retries rather than ending the listener.
                1 => SocketSetupNextAction::Retry,
            }

            "the interface bind budget is exhausted" {
                // Exhaustion returns the bind error so listener cleanup remains explicit.
                0 => SocketSetupNextAction::Return,
            }
        );
    }

    /// Verifies real IPv4 interface-binding exhaustion returns an error because listener cleanup
    /// cannot run if setup still panics.
    #[tokio::test(start_paused = true)]
    async fn get_socket_returns_after_interface_retry_exhaustion() {
        // Use a deliberately absent device so every production bind attempt takes the terminal retry path.
        let result = get_socket(
            "127.0.0.1:0".parse().unwrap(),
            "nico-missing-interface".to_string(),
            &carbide_instrument::Instrumentation::from_meter_provider(
                &opentelemetry::metrics::noop::NoopMeterProvider::new(),
            ),
        )
        .await;

        // Completing with an I/O error proves retry exhaustion returned through the production helper.
        assert!(matches!(result, Err(DhcpError::IoError(_))));
    }

    /// DHCPv6 listeners always admit link-local discovery, while site-scoped
    /// relay discovery is included only when requested by the serving mode.
    #[test]
    fn multicast_groups_follow_listener_policy() {
        for (scenario, join_site_scoped_group, expected) in [
            // Direct-only DPU listeners join only the link-scoped group.
            ("link scope only", false, vec![DHCPV6_LINK_SCOPED_GROUP]),
            // Controller listeners also join the relay-to-server group.
            (
                "link and site scopes",
                true,
                vec![DHCPV6_LINK_SCOPED_GROUP, DHCPV6_SITE_SCOPED_GROUP],
            ),
        ] {
            assert_eq!(
                dhcp_v6_multicast_groups(join_site_scoped_group).collect::<Vec<_>>(),
                expected,
                "{scenario}"
            );
        }
    }
}
