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

//! NVLink partition management through Rack Manager (RMS) instead of a direct
//! NMX-C connection.
//!
//! [`RmsNmxcPool`] is a [`NmxcPool`] whose clients speak RMS's NVLink cluster
//! RPCs and present the answers as NMX-C messages. The partition monitor
//! therefore runs unchanged on either backend; `nvlink_config.backend` picks
//! the pool at startup. Only the calls the monitor makes are supported.

use std::sync::Arc;

use libnmxc::nmxc_model as nmx;
use libnmxc::{Endpoint, Nmxc, NmxcError, NmxcPool};
use librms::protos::rack_manager as rms;
use librms::{RackManagerError, RmsApi};

/// gRPC `RESOURCE_EXHAUSTED`, which RMS uses for NMX-C's `NMX_ST_RESOURCE_EXHAUSTED`.
const GRPC_RESOURCE_EXHAUSTED: i32 = 8;

/// A [`NmxcPool`] that reaches NMX-C through RMS.
pub struct RmsNmxcPool {
    rms: Arc<dyn RmsApi>,
}

impl RmsNmxcPool {
    pub fn new(rms: Arc<dyn RmsApi>) -> Self {
        Self { rms }
    }
}

#[async_trait::async_trait]
impl NmxcPool for RmsNmxcPool {
    async fn create_client(&self, endpoint: Endpoint) -> Result<Box<dyn Nmxc>, NmxcError> {
        let host = switch_host(&endpoint)?;
        Ok(Box::new(RmsNmxc {
            api: self.rms.clone(),
            target: rms::NvlinkClusterTarget {
                switch_hosts: vec![host],
                domain: None,
            },
        }))
    }
}

/// The switch address RMS is told to use. RMS addresses a switch by IP and
/// chooses the NMX-C port itself, so a hostname is refused here rather than on
/// every later call.
fn switch_host(endpoint: &Endpoint) -> Result<String, NmxcError> {
    let host = endpoint
        .uri
        .host()
        .map(|h| h.trim_matches(['[', ']']))
        .unwrap_or_default();
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| {
            NmxcError::InvalidEndpoint(format!(
                "{}: the RMS NVLink backend needs the switch's IP address, not a hostname",
                endpoint.uri
            ))
        })
}

struct RmsNmxc {
    api: Arc<dyn RmsApi>,
    target: rms::NvlinkClusterTarget,
}

/// RMS reports NMX-C's `NMX_ST_RESOURCE_EXHAUSTED` as gRPC `RESOURCE_EXHAUSTED`;
/// the monitor's multicast-groups fallback keys on the NMX-C return code.
fn map_err(operation: &'static str, error: RackManagerError) -> NmxcError {
    match error {
        RackManagerError::ApiInvocationError(status)
            if status.code() as i32 == GRPC_RESOURCE_EXHAUSTED =>
        {
            NmxcError::NmxReturnCode {
                return_code: nmx::StReturnCode::NmxStResourceExhausted as i32,
                operation,
            }
        }
        RackManagerError::ApiInvocationError(status) => NmxcError::Status(status),
        other => NmxcError::invalid_response(other.to_string()),
    }
}

fn unsupported<T>(method: &str) -> Result<T, NmxcError> {
    Err(NmxcError::invalid_response(format!(
        "{method} is not available through the RMS NVLink backend"
    )))
}

fn success_header(domain_uuid: String) -> nmx::ServerHeader {
    nmx::ServerHeader {
        domain_uuid,
        app_uuid: String::new(),
        app_ver: String::new(),
        return_code: nmx::StReturnCode::NmxStSuccess as i32,
    }
}

fn partition_id(id: u32) -> Option<nmx::PartitionId> {
    Some(nmx::PartitionId { partition_id: id })
}

/// The partition id of a request. RMS addresses partitions by id only.
fn require_partition_id(id: Option<&nmx::PartitionId>) -> Result<u32, NmxcError> {
    match id {
        Some(id) if id.partition_id != 0 => Ok(id.partition_id),
        _ => Err(NmxcError::invalid_response(
            "the RMS NVLink backend addresses partitions by id; a partition id is required",
        )),
    }
}

fn require_gpu_uids(gpus: &[nmx::GpuResourceId]) -> Result<Vec<u64>, NmxcError> {
    gpus.iter()
        .map(|gpu| match gpu.resource_id {
            Some(nmx::gpu_resource_id::ResourceId::GpuUid(uid)) => Ok(uid),
            _ => Err(NmxcError::invalid_response(
                "the RMS NVLink backend identifies GPUs by UID",
            )),
        })
        .collect()
}

fn location_info(location: Option<rms::NvlinkLocation>) -> nmx::LocationInfo {
    nmx::LocationInfo {
        chassis_serial_number: String::new(),
        tray_index: 0,
        location: location.map(|l| nmx::Location {
            chassis_id: l.chassis_id,
            slot_id: l.slot_id,
            host_id: l.host_id,
        }),
    }
}

// The neutral health and resiliency enums deliberately share NMX-C's numbering
// (`conversions_keep_nmx_c_numbering` pins that), so values pass through as-is.
fn partition_info(p: rms::NvlinkPartition) -> nmx::PartitionInfo {
    nmx::PartitionInfo {
        partition_id: partition_id(p.partition_id),
        name: p.name,
        num_gpus: p.gpu_uids.len() as u32,
        gpu_location_list: vec![],
        gpu_uid_list: p.gpu_uids,
        health: p.health,
        partition_type: nmx::PartitionType::NmxPartitionTypeGpuuidBased as i32,
        num_allocated_multicast_groups: 0,
        attr: p.attributes.map(|a| nmx::PartitionAttr {
            resiliency_mode: a.resiliency_mode,
            multicast_groups_limit: a.multicast_groups_limit,
        }),
    }
}

#[async_trait::async_trait]
impl Nmxc for RmsNmxc {
    async fn hello(&mut self, _gateway_id: &str) -> Result<nmx::ServerHello, NmxcError> {
        let resp = self
            .api
            .get_nvlink_cluster_info(rms::GetNvlinkClusterInfoRequest {
                target: Some(self.target.clone()),
            })
            .await
            .map_err(|e| map_err("GetNvlinkClusterInfo", e))?;
        Ok(nmx::ServerHello {
            server_header: Some(success_header(resp.domain_id)),
            components_ver: resp
                .components
                .into_iter()
                .map(|c| nmx::KeyValPair {
                    key: c.name,
                    value: c.version,
                })
                .collect(),
            capabilities: vec![],
            host_os_details: String::new(),
            major_version: 0,
            minor_version: 0,
        })
    }

    async fn get_partition_info_list(
        &mut self,
        request: nmx::GetPartitionInfoListRequest,
    ) -> Result<nmx::GetPartitionInfoListResponse, NmxcError> {
        let resp = self
            .api
            .list_nvlink_partitions(rms::ListNvlinkPartitionsRequest {
                target: Some(self.target.clone()),
            })
            .await
            .map_err(|e| map_err("ListNvlinkPartitions", e))?;
        // RMS lists every partition; apply the id filter NMX-C would have.
        let wanted: Vec<u32> = request
            .partition_id_list
            .iter()
            .map(|id| id.partition_id)
            .collect();
        let partition_info_list = resp
            .partitions
            .into_iter()
            .filter(|p| wanted.is_empty() || wanted.contains(&p.partition_id))
            .map(partition_info)
            .collect();
        Ok(nmx::GetPartitionInfoListResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            partition_info_list,
        })
    }

    async fn get_gpu_info_list(
        &mut self,
        _request: nmx::GetGpuInfoListRequest,
    ) -> Result<nmx::GetGpuInfoListResponse, NmxcError> {
        let resp = self
            .api
            .list_nvlink_gpus(rms::ListNvlinkGpusRequest {
                target: Some(self.target.clone()),
            })
            .await
            .map_err(|e| map_err("ListNvlinkGpus", e))?;
        Ok(nmx::GetGpuInfoListResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            gpu_info_list: resp
                .gpus
                .into_iter()
                .map(|g| nmx::GpuInfo {
                    loc: Some(location_info(g.location)),
                    gpu_id: 0,
                    gpu_uid: g.gpu_uid,
                    gpu_health: g.health,
                    partition_id: g.partition_id.and_then(partition_id),
                })
                .collect(),
        })
    }

    async fn get_compute_node_info_list(
        &mut self,
        _request: nmx::GetComputeNodeInfoListRequest,
    ) -> Result<nmx::GetComputeNodeInfoListResponse, NmxcError> {
        let resp = self
            .api
            .list_nvlink_compute_nodes(rms::ListNvlinkComputeNodesRequest {
                target: Some(self.target.clone()),
            })
            .await
            .map_err(|e| map_err("ListNvlinkComputeNodes", e))?;
        Ok(nmx::GetComputeNodeInfoListResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            node_info_list: resp
                .compute_nodes
                .into_iter()
                .map(|n| nmx::ComputeNodeInfo {
                    loc: Some(location_info(n.location)),
                    num_gpus: 0,
                    node_health: n.health,
                    partition_id_list: n
                        .partition_ids
                        .into_iter()
                        .map(|id| nmx::PartitionId { partition_id: id })
                        .collect(),
                })
                .collect(),
        })
    }

    async fn create_partition(
        &mut self,
        request: nmx::CreatePartitionRequest,
    ) -> Result<nmx::CreatePartitionResponse, NmxcError> {
        let gpu_uids = require_gpu_uids(&request.gpu_resource_id)?;
        let resp = self
            .api
            .create_nvlink_partition(rms::CreateNvlinkPartitionRequest {
                target: Some(self.target.clone()),
                name: request.name,
                gpu_uids,
                attributes: request.attr.map(|a| rms::NvlinkPartitionAttributes {
                    resiliency_mode: a.resiliency_mode,
                    multicast_groups_limit: a.multicast_groups_limit,
                }),
            })
            .await
            .map_err(|e| map_err("CreateNvlinkPartition", e))?;
        Ok(nmx::CreatePartitionResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            partition_id: partition_id(resp.partition_id),
        })
    }

    async fn delete_partition(
        &mut self,
        request: nmx::DeletePartitionRequest,
    ) -> Result<nmx::DeletePartitionResponse, NmxcError> {
        let id = require_partition_id(request.partition_id.as_ref())?;
        self.api
            .delete_nvlink_partition(rms::DeleteNvlinkPartitionRequest {
                target: Some(self.target.clone()),
                partition_id: id,
            })
            .await
            .map_err(|e| map_err("DeleteNvlinkPartition", e))?;
        Ok(nmx::DeletePartitionResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            partition_id: partition_id(id),
        })
    }

    async fn add_gpus_to_partition(
        &mut self,
        request: nmx::UpdatePartitionRequest,
    ) -> Result<nmx::UpdatePartitionResponse, NmxcError> {
        let id = require_partition_id(request.partition_id.as_ref())?;
        self.api
            .add_gpus_to_nvlink_partition(rms::AddGpusToNvlinkPartitionRequest {
                target: Some(self.target.clone()),
                partition_id: id,
                gpu_uids: request.gpu_uid,
            })
            .await
            .map_err(|e| map_err("AddGpusToNvlinkPartition", e))?;
        Ok(nmx::UpdatePartitionResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            partition_id: partition_id(id),
        })
    }

    async fn remove_gpus_from_partition(
        &mut self,
        request: nmx::UpdatePartitionRequest,
    ) -> Result<nmx::UpdatePartitionResponse, NmxcError> {
        let id = require_partition_id(request.partition_id.as_ref())?;
        self.api
            .remove_gpus_from_nvlink_partition(rms::RemoveGpusFromNvlinkPartitionRequest {
                target: Some(self.target.clone()),
                partition_id: id,
                gpu_uids: request.gpu_uid,
            })
            .await
            .map_err(|e| map_err("RemoveGpusFromNvlinkPartition", e))?;
        Ok(nmx::UpdatePartitionResponse {
            server_header: Some(success_header(String::new())),
            context: None,
            partition_id: partition_id(id),
        })
    }

    async fn get_domain_properties(
        &mut self,
        _context: Option<nmx::Context>,
        _gateway_id: &str,
    ) -> Result<nmx::DomainProperties, NmxcError> {
        unsupported("GetDomainProperties")
    }

    async fn get_domain_state_info(
        &mut self,
        _context: Option<nmx::Context>,
        _gateway_id: &str,
    ) -> Result<nmx::DomainStateInfo, NmxcError> {
        unsupported("GetDomainStateInfo")
    }

    async fn get_topology_info(
        &mut self,
        _context: Option<nmx::Context>,
        _gateway_id: &str,
    ) -> Result<nmx::FmTopologyInfo, NmxcError> {
        unsupported("GetTopologyInfo")
    }

    async fn get_compute_node_count(
        &mut self,
        _request: nmx::GetComputeNodeCountRequest,
    ) -> Result<nmx::GetComputeNodeCountResponse, NmxcError> {
        unsupported("GetComputeNodeCount")
    }

    async fn get_switch_node_count(
        &mut self,
        _request: nmx::GetSwitchNodeCountRequest,
    ) -> Result<nmx::GetSwitchNodeCountResponse, NmxcError> {
        unsupported("GetSwitchNodeCount")
    }

    async fn get_switch_node_info_list(
        &mut self,
        _request: nmx::GetSwitchNodeInfoListRequest,
    ) -> Result<nmx::GetSwitchNodeInfoListResponse, NmxcError> {
        unsupported("GetSwitchNodeInfoList")
    }

    async fn get_partition_count(
        &mut self,
        _request: nmx::GetPartitionCountRequest,
    ) -> Result<nmx::GetPartitionCountResponse, NmxcError> {
        unsupported("GetPartitionCount")
    }

    async fn get_partition_id_list(
        &mut self,
        _request: nmx::GetPartitionIdListRequest,
    ) -> Result<nmx::GetPartitionIdListResponse, NmxcError> {
        unsupported("GetPartitionIdList")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_keep_nmx_c_numbering() {
        use rms::NvlinkResiliencyMode as R;
        use rms::{NvlinkComputeNodeHealth as C, NvlinkGpuHealth as G, NvlinkPartitionHealth as P};
        let pairs = [
            (
                P::Healthy as i32,
                nmx::PartitionHealth::NmxPartitionHealthHealthy as i32,
            ),
            (
                P::DegradedBandwidth as i32,
                nmx::PartitionHealth::NmxPartitionHealthDegradedBandwidth as i32,
            ),
            (
                P::Degraded as i32,
                nmx::PartitionHealth::NmxPartitionHealthDegraded as i32,
            ),
            (
                P::Unhealthy as i32,
                nmx::PartitionHealth::NmxPartitionHealthUnhealthy as i32,
            ),
            (
                G::Healthy as i32,
                nmx::GpuHealth::NmxGpuHealthHealthy as i32,
            ),
            (
                G::Degraded as i32,
                nmx::GpuHealth::NmxGpuHealthDegraded as i32,
            ),
            (
                G::NoNvlink as i32,
                nmx::GpuHealth::NmxGpuHealthNoNvlink as i32,
            ),
            (
                G::DegradedBandwidth as i32,
                nmx::GpuHealth::NmxGpuHealthDegradedBw as i32,
            ),
            (
                C::Healthy as i32,
                nmx::ComputeNodeHealth::NmxComputeNodeHealthHealthy as i32,
            ),
            (
                C::Degraded as i32,
                nmx::ComputeNodeHealth::NmxComputeNodeHealthDegraded as i32,
            ),
            (
                C::Unhealthy as i32,
                nmx::ComputeNodeHealth::NmxComputeNodeHealthUnhealthy as i32,
            ),
            (
                R::FullBandwidth as i32,
                nmx::ResiliencyMode::NmxResiliencyModeFullBandwidth as i32,
            ),
            (
                R::AdaptiveBandwidth as i32,
                nmx::ResiliencyMode::NmxResiliencyModeAdaptiveBandwidth as i32,
            ),
            (
                R::UserActionRequired as i32,
                nmx::ResiliencyMode::NmxResiliencyModeUserActionRequired as i32,
            ),
        ];
        for (neutral, nmx_c) in pairs {
            assert_eq!(neutral, nmx_c);
        }
    }

    #[test]
    fn the_switch_host_must_be_an_ip_address() {
        let host = |url: &str| switch_host(&Endpoint::new(url).unwrap());
        assert_eq!(host("https://10.0.0.1:9370").unwrap(), "10.0.0.1");
        assert_eq!(host("http://[fd00::1]:9370").unwrap(), "fd00::1");
        assert!(host("https://switch-1.example:9370").is_err());
    }

    #[test]
    fn partitions_are_addressed_by_id_and_gpus_by_uid() {
        assert!(require_partition_id(None).is_err());
        assert!(require_partition_id(partition_id(0).as_ref()).is_err());
        assert_eq!(require_partition_id(partition_id(7).as_ref()).unwrap(), 7);

        let uid = nmx::GpuResourceId {
            resource_id: Some(nmx::gpu_resource_id::ResourceId::GpuUid(42)),
        };
        assert_eq!(require_gpu_uids(&[uid]).unwrap(), vec![42]);
        let by_location = nmx::GpuResourceId {
            resource_id: Some(nmx::gpu_resource_id::ResourceId::GpuLocation(
                nmx::GpuLocation::default(),
            )),
        };
        assert!(require_gpu_uids(&[by_location]).is_err());
    }

    #[test]
    fn partition_info_carries_the_neutral_fields() {
        let info = partition_info(rms::NvlinkPartition {
            partition_id: 3,
            name: "p".into(),
            gpu_uids: vec![1, 2],
            health: rms::NvlinkPartitionHealth::Healthy as i32,
            is_default: false,
            attributes: Some(rms::NvlinkPartitionAttributes {
                resiliency_mode: 0,
                multicast_groups_limit: 5,
            }),
        });
        assert_eq!(info.partition_id, partition_id(3));
        assert_eq!(info.gpu_uid_list, vec![1, 2]);
        assert_eq!(info.num_gpus, 2);
        assert_eq!(info.attr.unwrap().multicast_groups_limit, 5);
    }
}
