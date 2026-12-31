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
use std::fmt::Debug;
use std::net::Ipv4Addr;
use std::sync::Arc;

use bmc_mock::{HardwareType, MachineInfo};
use dhcproto::v4::MessageType;
use mac_address::MacAddress;
use rpc::forge::ManagedHostNetworkConfigResponse;
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::api_client::{ApiClient, ClientApiError};
use crate::config::{DhcpType, MachineATronConfig};
use crate::dhcp_wrapper_udp::UdpDhcpClient;
pub use crate::dhcp_wrapper_udp::UdpDhcpService;

pub(super) type DhcpRelayResult<T> = Result<T, DhcpRelayError>;

#[derive(Debug)]
pub(super) struct DhcpRequestInfo {
    pub(super) mac_address: MacAddress,
    pub(super) relay_address: Ipv4Addr,
    pub(super) vendor_class: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DhcpRequester {
    Bmc,
    System,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DhcpMachine {
    Dpu,
    Host(HardwareType),
}

impl From<&MachineInfo> for DhcpMachine {
    fn from(machine_info: &MachineInfo) -> Self {
        match machine_info {
            MachineInfo::Dpu(_) => Self::Dpu,
            MachineInfo::Host(host) => Self::Host(host.hw_type),
        }
    }
}

pub(crate) fn vendor_class(
    machine_info: &MachineInfo,
    requester: DhcpRequester,
) -> Option<&'static str> {
    vendor_class_for(DhcpMachine::from(machine_info), requester)
}

fn vendor_class_for(machine: DhcpMachine, requester: DhcpRequester) -> Option<&'static str> {
    match (machine, requester) {
        (DhcpMachine::Dpu, DhcpRequester::Bmc) => Some("NVIDIA/BF/BMC"),
        (DhcpMachine::Dpu, DhcpRequester::System) => Some("NVIDIA/BF/OOB"),
        (
            DhcpMachine::Host(HardwareType::DellPowerEdgeR750 | HardwareType::DellPowerEdgeR760Bf4),
            DhcpRequester::Bmc,
        ) => Some("iDRAC"),
        (DhcpMachine::Host(HardwareType::HpeProliantDl380aGen11), DhcpRequester::Bmc) => {
            Some("CPQRIB3")
        }
        // These BMCs have no verified DHCP vendor class, so omit option 60 rather than
        // reporting a value that may cause Carbide to misidentify the requester.
        (
            DhcpMachine::Host(
                HardwareType::WiwynnGB200Nvl
                | HardwareType::LenovoGB300Nvl
                | HardwareType::NvidiaDgxGb300
                | HardwareType::SupermicroGb300Nvl
                | HardwareType::NvidiaDgxVr
                | HardwareType::LiteOnPowerShelf
                | HardwareType::DeltaPowerShelf
                | HardwareType::NvidiaSwitchNd5200Ld
                | HardwareType::NvidiaSwitchN5700Ld
                | HardwareType::NvidiaDgxH100
                | HardwareType::GenericAmi
                | HardwareType::GenericSupermicro
                | HardwareType::SupermicroX13,
            ),
            DhcpRequester::Bmc,
        ) => None,
        (
            DhcpMachine::Host(
                HardwareType::DellPowerEdgeR750
                | HardwareType::DellPowerEdgeR760Bf4
                | HardwareType::WiwynnGB200Nvl
                | HardwareType::LenovoGB300Nvl
                | HardwareType::NvidiaDgxGb300
                | HardwareType::SupermicroGb300Nvl
                | HardwareType::NvidiaDgxVr
                | HardwareType::LiteOnPowerShelf
                | HardwareType::DeltaPowerShelf
                | HardwareType::NvidiaSwitchNd5200Ld
                | HardwareType::NvidiaSwitchN5700Ld
                | HardwareType::NvidiaDgxH100
                | HardwareType::GenericAmi
                | HardwareType::HpeProliantDl380aGen11
                | HardwareType::GenericSupermicro
                | HardwareType::SupermicroX13,
            ),
            DhcpRequester::System,
        ) => Some("PXEClient:Arch:00007:UNDI:003000"),
    }
}

#[derive(Clone, Debug)]
pub(super) struct DhcpResponseInfo {
    pub(super) ip_address: Ipv4Addr,
}

#[derive(Clone, Debug)]
pub enum DhcpClient {
    Api(ApiClient),
    UdpRelay(UdpDhcpClient),
}

impl DhcpClient {
    pub async fn start(
        config: &MachineATronConfig,
        api_client: ApiClient,
    ) -> eyre::Result<(Self, Option<UdpDhcpService>)> {
        match config.dhcp {
            DhcpType::Api {} => Ok((Self::Api(api_client), None)),
            DhcpType::UdpRelay {
                server_address,
                listen_address,
                advertise_address,
            } => {
                let (client, service) =
                    UdpDhcpClient::start(server_address, listen_address, advertise_address).await?;
                Ok((Self::UdpRelay(client), Some(service)))
            }
        }
    }

    pub(super) async fn request_ip(
        &self,
        request_info: DhcpRequestInfo,
    ) -> DhcpRelayResult<DhcpResponseInfo> {
        match self {
            Self::Api(api_client) => request_ip_from_api(api_client, request_info).await,
            Self::UdpRelay(client) => client.request_ip(request_info).await,
        }
    }
}

async fn request_ip_from_api(
    api_client: &ApiClient,
    request_info: DhcpRequestInfo,
) -> DhcpRelayResult<DhcpResponseInfo> {
    tracing::debug!(
        mac_address = %request_info.mac_address,
        "Requesting IP address",
    );

    let dhcp_record = api_client
        .discover_dhcp(
            request_info.mac_address,
            request_info.relay_address.to_string(),
            None,
            request_info.vendor_class,
        )
        .await
        .inspect_err(|e| {
            tracing::warn!(
                error = %e,
                "discover_dhcp failed",
            );
        })?;

    tracing::info!(
        mac_address = %request_info.mac_address,
        relay_address = %request_info.relay_address,
        assigned_address = %dhcp_record.address,
        machine_id = ?dhcp_record.machine_id,
        "DHCP request received an address",
    );

    let response_info = DhcpResponseInfo {
        ip_address: dhcp_record.address.parse::<Ipv4Addr>().map_err(|e| {
            DhcpRelayError::InvalidDhcpRecord(format!(
                "{} is not an IPv4 address: {}",
                dhcp_record.address, e
            ))
        })?,
    };

    Ok(response_info)
}

#[derive(thiserror::Error, Debug)]
pub(super) enum DhcpRelayError {
    #[error("client API error: {0}")]
    ClientApiError(#[from] ClientApiError),
    #[error("invalid DHCP record: {0}")]
    InvalidDhcpRecord(String),
    #[error("invalid DHCP packet: {0}")]
    InvalidDhcpPacket(String),
    #[error("DHCP I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("DHCP transaction ID {0} is already active")]
    TransactionCollision(u32),
    #[error("timed out waiting for {expected_type:?} for DHCP transaction {xid}")]
    ResponseTimeout {
        xid: u32,
        expected_type: MessageType,
    },
    #[error("DHCP response receiver stopped")]
    ResponseReceiverStopped,
    #[error("DHCP server returned NAK for transaction {0}")]
    NegativeAcknowledgement(u32),
}

impl From<tonic::Status> for DhcpRelayError {
    fn from(s: tonic::Status) -> Self {
        Self::ClientApiError(ClientApiError::from(s))
    }
}

/// A DpuDhcpRelay forms a channel that links between a HostMachine and the DpuMachine which is
/// performing DHCP requests on its behalf. It's a PCIe bus in a tokio channel. :-D
///
/// A DPU synthesizes DHCP responses from its managed host network config, so it doesn't need any
/// additional API calls (since it should already have the config cached when it's booted.)
///
/// HostMachines can use HostEnd to send requests (no info needed) to which the DpuEnd will reply.
/// DpuMachines are expected to call [`DpuDhcpRelayServer::spawn`] from the DpuEnd when they are in
/// a steady (booted) state (and have a ManagedHostNetworkConfig.)
#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)] // Dumb lint. "End" is a semantically important suffix here.
pub(super) enum DpuDhcpRelay {
    HostEnd(mpsc::UnboundedSender<DhcpRelayReply>),
    DpuEnd(DpuDhcpRelayServer),
}

pub(super) type DhcpRelayReply = oneshot::Sender<DhcpRelayResult<DhcpResponseInfo>>;

#[derive(Debug, Clone)]
pub(super) struct DpuDhcpRelayServer {
    request_rx: Arc<RwLock<mpsc::UnboundedReceiver<DhcpRelayReply>>>,
}

pub(super) struct DpuDhcpRelayHandle {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl DpuDhcpRelayHandle {
    pub(super) async fn stop(&mut self) {
        drop(self.stop.take());
        let _ = (&mut self.task).await;
    }
}

impl DpuDhcpRelayServer {
    pub(super) fn new(reply_rx: mpsc::UnboundedReceiver<DhcpRelayReply>) -> Self {
        Self {
            request_rx: Arc::new(RwLock::new(reply_rx)),
        }
    }

    /// Run a DHCP server that replies to requests by vending IP's from the given
    /// [`ManagedHostNetworkConfigResponse`], in a background task, and return a stop handle. The
    /// service will stop once the stop handle is dropped.
    ///
    /// Only one service will run at a time, so if a prior call to spawn() is still running, this
    /// task will not start accepting requests until the prior task is complete.
    /// Only the DPU selected as primary by Core can spawn a relay.
    ///
    /// The caller, [`MachineStateMachine`], stores the stop handle in the MachineUp state, so it is
    /// implicitly dropped (and this task stopped) when the mock DPU is rebooted.
    pub(super) fn spawn(
        &self,
        network_config: ManagedHostNetworkConfigResponse,
    ) -> Option<DpuDhcpRelayHandle> {
        if !network_config.is_primary_dpu {
            return None;
        }

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let request_rx = self.request_rx.clone();
        let task = tokio::spawn(async move {
            // Only one DHCP relay at a time can respond to requests.
            let mut request_rx = tokio::select! {
                biased;
                _ = &mut stop_rx => return,
                request_rx = request_rx.write() => request_rx,
            };
            loop {
                tokio::select! {
                    _ = &mut stop_rx => {
                        tracing::info!("DPU shutting down, not serving DHCP requests from host");
                        break;
                    }
                    result = request_rx.recv() => {
                        let Some(reply) = result else {
                            tracing::info!("DpuDhcpRelay request channel closed, shutting down");
                            break;
                        };
                        reply.send(synthesize_dhcp_response_for_host(&network_config)).ok();
                    }
                }
            }
        });
        Some(DpuDhcpRelayHandle {
            stop: Some(stop_tx),
            task,
        })
    }
}

// Synthesize a DHCP response given the provided ManagedHostNetworkConfigResponse.
#[allow(deprecated)]
fn synthesize_dhcp_response_for_host(
    managed_host_config: &ManagedHostNetworkConfigResponse,
) -> DhcpRelayResult<DhcpResponseInfo> {
    let interface = if managed_host_config.use_admin_network {
        vec![managed_host_config.admin_interface.clone().ok_or_else(|| {
            DhcpRelayError::InvalidDhcpRecord("Admin interface is invalid.".to_string())
        })?]
    } else {
        // TODO: As of now MAT does not support VF, so assuming that only one interface is present
        // in tenant interface.
        managed_host_config.tenant_interfaces.clone()
    };

    let ip = interface[0]
        .ip
        .as_deref()
        .ok_or_else(|| {
            DhcpRelayError::InvalidDhcpRecord("interface IPv4 address is missing".to_string())
        })?
        .parse::<Ipv4Addr>()
        .map_err(|x| DhcpRelayError::InvalidDhcpRecord(x.to_string()))?;

    Ok(DhcpResponseInfo { ip_address: ip })
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};

    use super::*;

    #[tokio::test]
    async fn relay_stops_while_waiting_for_request_receiver() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let relay = DpuDhcpRelayServer::new(rx);
        let held_receiver = relay.request_rx.write().await;
        let mut handle = relay
            .spawn(ManagedHostNetworkConfigResponse {
                is_primary_dpu: true,
                ..Default::default()
            })
            .expect("Core's primary DPU can serve the relay");
        tokio::time::timeout(std::time::Duration::from_secs(1), handle.stop())
            .await
            .expect("shutdown waits for the relay task, even with the receiver held");
        drop(held_receiver);
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn only_the_primary_dpu_serves_the_shared_relay() {
        let (tx, rx) = mpsc::unbounded_channel();
        let first_dpu = DpuDhcpRelayServer::new(rx);
        let second_dpu = first_dpu.clone();
        let mut config = ManagedHostNetworkConfigResponse {
            use_admin_network: true,
            admin_interface: Some(rpc::forge::FlatInterfaceConfig {
                ip: Some("192.0.2.20".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(first_dpu.spawn(config.clone()).is_none());

        config.is_primary_dpu = true;
        let mut handle = second_dpu
            .spawn(config)
            .expect("Core selected the second DPU as primary");
        let (reply, response) = oneshot::channel();
        tx.send(reply).unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(1), response)
            .await
            .expect("the primary DPU must answer the host request")
            .unwrap()
            .unwrap();
        assert_eq!(response.ip_address, Ipv4Addr::new(192, 0, 2, 20));
        handle.stop().await;
    }

    #[test]
    fn derives_vendor_class_from_requester_and_machine() {
        check_values(
            [
                Check {
                    scenario: "DPU BMC",
                    input: (DhcpMachine::Dpu, DhcpRequester::Bmc),
                    expect: Some("NVIDIA/BF/BMC"),
                },
                Check {
                    scenario: "DPU system OOB interface",
                    input: (DhcpMachine::Dpu, DhcpRequester::System),
                    expect: Some("NVIDIA/BF/OOB"),
                },
                Check {
                    scenario: "Dell R750 BMC",
                    input: (
                        DhcpMachine::Host(HardwareType::DellPowerEdgeR750),
                        DhcpRequester::Bmc,
                    ),
                    expect: Some("iDRAC"),
                },
                Check {
                    scenario: "Dell R760 BMC",
                    input: (
                        DhcpMachine::Host(HardwareType::DellPowerEdgeR760Bf4),
                        DhcpRequester::Bmc,
                    ),
                    expect: Some("iDRAC"),
                },
                Check {
                    scenario: "HPE BMC",
                    input: (
                        DhcpMachine::Host(HardwareType::HpeProliantDl380aGen11),
                        DhcpRequester::Bmc,
                    ),
                    expect: Some("CPQRIB3"),
                },
                Check {
                    scenario: "unrecognized host BMC",
                    input: (
                        DhcpMachine::Host(HardwareType::GenericAmi),
                        DhcpRequester::Bmc,
                    ),
                    expect: None,
                },
                Check {
                    scenario: "host system PXE client",
                    input: (
                        DhcpMachine::Host(HardwareType::GenericAmi),
                        DhcpRequester::System,
                    ),
                    expect: Some("PXEClient:Arch:00007:UNDI:003000"),
                },
                Check {
                    scenario: "N5700_LD BMC has no verified vendor class",
                    input: (
                        DhcpMachine::Host(HardwareType::NvidiaSwitchN5700Ld),
                        DhcpRequester::Bmc,
                    ),
                    expect: None,
                },
                Check {
                    scenario: "N5700_LD NVOS PXE client",
                    input: (
                        DhcpMachine::Host(HardwareType::NvidiaSwitchN5700Ld),
                        DhcpRequester::System,
                    ),
                    expect: Some("PXEClient:Arch:00007:UNDI:003000"),
                },
            ],
            |(machine, requester)| vendor_class_for(machine, requester),
        );
    }
}
