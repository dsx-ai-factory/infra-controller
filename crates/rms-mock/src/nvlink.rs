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

//! NVLink cluster RPCs.
//!
//! One in-memory NVLink domain stands in for the NMX-C behind every target:
//! the GPUs come from the configuration, partitions are held in memory, and
//! the target's switch hosts are only checked for presence. Errors use the
//! status codes the real RMS maps NMX-C failures to, so a client's handling of
//! `ALREADY_EXISTS`, `NOT_FOUND` and `RESOURCE_EXHAUSTED` can be exercised.

use std::collections::BTreeMap;
use std::sync::Mutex;

use tonic::{Request, Response, Status};

use crate::{RmsMock, RmsMockConfig, lock, rms};

/// GPUs per simulated compute node.
const GPUS_PER_NODE: usize = 4;

struct Partition {
    name: String,
    gpu_uids: Vec<u64>,
    attributes: rms::NvlinkPartitionAttributes,
}

#[derive(Default)]
struct Data {
    partitions: BTreeMap<u32, Partition>,
    next_id: u32,
}

/// Partitions of the simulated domain.
pub(crate) struct NvlinkState {
    data: Mutex<Data>,
}

impl NvlinkState {
    pub(crate) fn new() -> Self {
        Self {
            data: Mutex::new(Data {
                next_id: 1,
                ..Data::default()
            }),
        }
    }
}

fn check_target(target: Option<&rms::NvlinkClusterTarget>) -> Result<(), Status> {
    match target {
        Some(t) if !t.switch_hosts.is_empty() => Ok(()),
        _ => Err(Status::invalid_argument(
            "target.switch_hosts must name at least one switch",
        )),
    }
}

fn gpu_known(config: &RmsMockConfig, uid: u64) -> bool {
    config.nvlink_gpu_uids.contains(&uid)
}

fn partition_of(data: &Data, uid: u64) -> Option<u32> {
    data.partitions
        .iter()
        .find(|(_, p)| p.gpu_uids.contains(&uid))
        .map(|(id, _)| *id)
}

/// Every GPU must exist and, for an addition, be free; none may repeat.
fn check_gpus(
    config: &RmsMockConfig,
    data: &Data,
    uids: &[u64],
    must_be_free: bool,
) -> Result<(), Status> {
    if uids.is_empty() {
        return Err(Status::invalid_argument("gpu_uids must not be empty"));
    }
    for (i, uid) in uids.iter().enumerate() {
        if uids[..i].contains(uid) {
            return Err(Status::invalid_argument(format!("duplicate GPU {uid}")));
        }
        if !gpu_known(config, *uid) {
            return Err(Status::invalid_argument(format!("unknown GPU {uid}")));
        }
        if must_be_free && let Some(id) = partition_of(data, *uid) {
            return Err(Status::invalid_argument(format!(
                "GPU {uid} is already in partition {id}"
            )));
        }
    }
    Ok(())
}

fn location(index: usize) -> rms::NvlinkLocation {
    rms::NvlinkLocation {
        chassis_id: 1,
        slot_id: 1,
        host_id: (index / GPUS_PER_NODE) as u64,
    }
}

fn wire_partition(id: u32, p: &Partition) -> rms::NvlinkPartition {
    rms::NvlinkPartition {
        partition_id: id,
        name: p.name.clone(),
        gpu_uids: p.gpu_uids.clone(),
        health: rms::NvlinkPartitionHealth::Healthy as i32,
        is_default: false,
        attributes: Some(p.attributes),
    }
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn get_nvlink_cluster_info(
    mock: &RmsMock,
    request: Request<rms::GetNvlinkClusterInfoRequest>,
) -> Result<Response<rms::GetNvlinkClusterInfoResponse>, Status> {
    check_target(request.get_ref().target.as_ref())?;
    Ok(Response::new(rms::GetNvlinkClusterInfoResponse {
        domain_id: mock.config.nvlink_domain_id.clone(),
        components: vec![rms::NvlinkComponentVersion {
            name: "nmx-c".to_owned(),
            version: "rms-mock".to_owned(),
        }],
    }))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn get_nvlink_domain_properties(
    mock: &RmsMock,
    request: Request<rms::GetNvlinkDomainPropertiesRequest>,
) -> Result<Response<rms::GetNvlinkDomainPropertiesResponse>, Status> {
    check_target(request.get_ref().target.as_ref())?;
    let gpus = mock.config.nvlink_gpu_uids.len() as u32;
    Ok(Response::new(rms::GetNvlinkDomainPropertiesResponse {
        properties: Some(rms::NvlinkDomainProperties {
            max_compute_nodes: gpus.div_ceil(GPUS_PER_NODE as u32),
            max_gpus_per_compute_node: GPUS_PER_NODE as u32,
            max_num_partitions: gpus,
            ..rms::NvlinkDomainProperties::default()
        }),
    }))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn list_nvlink_partitions(
    mock: &RmsMock,
    request: Request<rms::ListNvlinkPartitionsRequest>,
) -> Result<Response<rms::ListNvlinkPartitionsResponse>, Status> {
    check_target(request.get_ref().target.as_ref())?;
    let data = lock(&mock.nvlink.data);
    Ok(Response::new(rms::ListNvlinkPartitionsResponse {
        partitions: data
            .partitions
            .iter()
            .map(|(id, p)| wire_partition(*id, p))
            .collect(),
    }))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn create_nvlink_partition(
    mock: &RmsMock,
    request: Request<rms::CreateNvlinkPartitionRequest>,
) -> Result<Response<rms::CreateNvlinkPartitionResponse>, Status> {
    let req = request.into_inner();
    check_target(req.target.as_ref())?;
    if req.name.is_empty() {
        return Err(Status::invalid_argument("name must not be empty"));
    }
    let attributes = req.attributes.unwrap_or_default();
    // NMX-C runs out of multicast groups for a large limit; clients fall back
    // to a limit of zero.
    if attributes.multicast_groups_limit > mock.config.nvlink_max_multicast_groups_limit {
        return Err(Status::resource_exhausted(
            "not enough multicast groups for the requested limit",
        ));
    }
    let mut data = lock(&mock.nvlink.data);
    if data.partitions.values().any(|p| p.name == req.name) {
        return Err(Status::already_exists(format!(
            "partition name {} is in use",
            req.name
        )));
    }
    check_gpus(&mock.config, &data, &req.gpu_uids, true)?;
    let id = data.next_id;
    data.next_id += 1;
    data.partitions.insert(
        id,
        Partition {
            name: req.name,
            gpu_uids: req.gpu_uids,
            attributes,
        },
    );
    Ok(Response::new(rms::CreateNvlinkPartitionResponse {
        partition_id: id,
    }))
}

fn require_id(id: u32) -> Result<u32, Status> {
    if id == 0 {
        Err(Status::invalid_argument("partition_id must be set"))
    } else {
        Ok(id)
    }
}

fn not_found(id: u32) -> Status {
    Status::not_found(format!("partition {id} does not exist"))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn delete_nvlink_partition(
    mock: &RmsMock,
    request: Request<rms::DeleteNvlinkPartitionRequest>,
) -> Result<Response<rms::DeleteNvlinkPartitionResponse>, Status> {
    let req = request.get_ref();
    check_target(req.target.as_ref())?;
    let id = require_id(req.partition_id)?;
    lock(&mock.nvlink.data)
        .partitions
        .remove(&id)
        .ok_or_else(|| not_found(id))?;
    Ok(Response::new(rms::DeleteNvlinkPartitionResponse {}))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn add_gpus_to_nvlink_partition(
    mock: &RmsMock,
    request: Request<rms::AddGpusToNvlinkPartitionRequest>,
) -> Result<Response<rms::AddGpusToNvlinkPartitionResponse>, Status> {
    let req = request.into_inner();
    check_target(req.target.as_ref())?;
    let id = require_id(req.partition_id)?;
    let mut data = lock(&mock.nvlink.data);
    if !data.partitions.contains_key(&id) {
        return Err(not_found(id));
    }
    check_gpus(&mock.config, &data, &req.gpu_uids, true)?;
    if let Some(p) = data.partitions.get_mut(&id) {
        p.gpu_uids.extend(req.gpu_uids);
    }
    Ok(Response::new(rms::AddGpusToNvlinkPartitionResponse {}))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn remove_gpus_from_nvlink_partition(
    mock: &RmsMock,
    request: Request<rms::RemoveGpusFromNvlinkPartitionRequest>,
) -> Result<Response<rms::RemoveGpusFromNvlinkPartitionResponse>, Status> {
    let req = request.into_inner();
    check_target(req.target.as_ref())?;
    let id = require_id(req.partition_id)?;
    let mut data = lock(&mock.nvlink.data);
    let partition = data.partitions.get_mut(&id).ok_or_else(|| not_found(id))?;
    if let Some(uid) = req
        .gpu_uids
        .iter()
        .find(|u| !partition.gpu_uids.contains(u))
    {
        return Err(Status::invalid_argument(format!(
            "GPU {uid} is not in partition {id}"
        )));
    }
    partition.gpu_uids.retain(|u| !req.gpu_uids.contains(u));
    Ok(Response::new(rms::RemoveGpusFromNvlinkPartitionResponse {}))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn list_nvlink_gpus(
    mock: &RmsMock,
    request: Request<rms::ListNvlinkGpusRequest>,
) -> Result<Response<rms::ListNvlinkGpusResponse>, Status> {
    check_target(request.get_ref().target.as_ref())?;
    let data = lock(&mock.nvlink.data);
    Ok(Response::new(rms::ListNvlinkGpusResponse {
        gpus: mock
            .config
            .nvlink_gpu_uids
            .iter()
            .enumerate()
            .map(|(i, uid)| rms::NvlinkGpu {
                gpu_uid: *uid,
                health: rms::NvlinkGpuHealth::Healthy as i32,
                partition_id: partition_of(&data, *uid),
                location: Some(location(i)),
            })
            .collect(),
    }))
}

#[allow(clippy::unused_async)] // needs async for `rack_manager_impl!` macro support
pub(crate) async fn list_nvlink_compute_nodes(
    mock: &RmsMock,
    request: Request<rms::ListNvlinkComputeNodesRequest>,
) -> Result<Response<rms::ListNvlinkComputeNodesResponse>, Status> {
    check_target(request.get_ref().target.as_ref())?;
    let data = lock(&mock.nvlink.data);
    let uids = &mock.config.nvlink_gpu_uids;
    Ok(Response::new(rms::ListNvlinkComputeNodesResponse {
        compute_nodes: uids
            .chunks(GPUS_PER_NODE)
            .enumerate()
            .map(|(node, gpus)| {
                let mut partition_ids: Vec<u32> = gpus
                    .iter()
                    .filter_map(|u| partition_of(&data, *u))
                    .collect();
                partition_ids.sort_unstable();
                partition_ids.dedup();
                rms::NvlinkComputeNode {
                    location: Some(location(node * GPUS_PER_NODE)),
                    health: rms::NvlinkComputeNodeHealth::Healthy as i32,
                    partition_ids,
                }
            })
            .collect(),
    }))
}
