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

//! The partition monitor's NMX-C calls, carried by `RmsNmxcPool` to an RMS
//! mock over gRPC: the NMX-C messages the monitor builds go in, RMS's NVLink
//! RPCs carry them, and NMX-C messages come back out.

use std::sync::Arc;

use carbide_nvlink_manager::rms_backend::RmsNmxcPool;
use libnmxc::nmxc_model as nmx;
use libnmxc::{Endpoint, Nmxc, NmxcPool};
use rms_mock::{RmsMock, RmsMockConfig, StaticInventory};

const GPUS: [u64; 8] = [
    0x1001, 0x1002, 0x1003, 0x1004, 0x1005, 0x1006, 0x1007, 0x1008,
];

/// A client of an RMS mock, reached the way the monitor reaches NMX-C: by the
/// switch's URL.
async fn nmxc_client(config: RmsMockConfig) -> Box<dyn Nmxc> {
    let mock = Arc::new(RmsMock::new(
        Arc::new(StaticInventory::new(Vec::new().into())),
        config,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, rms_mock::router(mock)).await.unwrap();
    });

    let rms_config = librms::client_config::RmsClientConfig::new(None, None, None, false);
    let rms = librms::RackManagerApi::new(&librms::client::RmsApiConfig::new(&url, &rms_config));
    RmsNmxcPool::new(Arc::new(rms))
        .create_client(Endpoint::new("https://10.0.0.1:9370").unwrap())
        .await
        .unwrap()
}

fn create_request(
    name: &str,
    gpus: &[u64],
    multicast_groups_limit: u32,
) -> nmx::CreatePartitionRequest {
    nmx::CreatePartitionRequest {
        context: None,
        name: name.to_owned(),
        gpu_resource_id: gpus
            .iter()
            .map(|&uid| nmx::GpuResourceId {
                resource_id: Some(nmx::gpu_resource_id::ResourceId::GpuUid(uid)),
            })
            .collect(),
        attr: Some(nmx::PartitionAttr {
            resiliency_mode: nmx::ResiliencyMode::NmxResiliencyModeUndefined as i32,
            multicast_groups_limit,
        }),
        partition_id: None,
        gateway_id: "nico".into(),
    }
}

fn update_request(id: u32, gpus: &[u64]) -> nmx::UpdatePartitionRequest {
    nmx::UpdatePartitionRequest {
        context: None,
        partition_id: Some(nmx::PartitionId { partition_id: id }),
        location_list: vec![],
        gpu_uid: gpus.to_vec(),
        gateway_id: "nico".into(),
        name: String::new(),
        reroute: true,
    }
}

async fn list(client: &mut Box<dyn Nmxc>) -> Vec<nmx::PartitionInfo> {
    client
        .get_partition_info_list(nmx::GetPartitionInfoListRequest {
            context: None,
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: "nico".into(),
        })
        .await
        .unwrap()
        .partition_info_list
}

#[tokio::test]
async fn hello_reports_the_domain_and_versions() {
    let config = RmsMockConfig::default();
    let domain = config.nvlink_domain_id.clone();
    let mut client = nmxc_client(config).await;

    let hello = client.hello("nico").await.unwrap();
    assert_eq!(hello.server_header.unwrap().domain_uuid, domain);
    assert!(!hello.components_ver.is_empty());
}

#[tokio::test]
async fn partition_lifecycle_round_trips_through_rms() {
    let mut client = nmxc_client(RmsMockConfig::default()).await;

    let id = client
        .create_partition(create_request("p1", &GPUS[..2], 0))
        .await
        .unwrap()
        .partition_id
        .unwrap()
        .partition_id;
    let partitions = list(&mut client).await;
    assert_eq!(partitions.len(), 1);
    assert_eq!(partitions[0].partition_id.unwrap().partition_id, id);
    assert_eq!(partitions[0].name, "p1");
    assert_eq!(partitions[0].gpu_uid_list, GPUS[..2]);
    assert_eq!(
        partitions[0].health,
        nmx::PartitionHealth::NmxPartitionHealthHealthy as i32
    );

    client
        .add_gpus_to_partition(update_request(id, &[GPUS[2]]))
        .await
        .unwrap();
    client
        .remove_gpus_from_partition(update_request(id, &[GPUS[0]]))
        .await
        .unwrap();
    assert_eq!(
        list(&mut client).await[0].gpu_uid_list,
        vec![GPUS[1], GPUS[2]]
    );

    // The GPU and compute-node views the monitor turns into metrics.
    let gpus = client
        .get_gpu_info_list(nmx::GetGpuInfoListRequest {
            context: None,
            attr: nmx::GpuAttr::NmxGpuAttrAll as i32,
            num_gpus: 0,
            loc: None,
            partition_id: None,
            gateway_id: "nico".into(),
            gpu_health: 0,
        })
        .await
        .unwrap()
        .gpu_info_list;
    assert_eq!(gpus.len(), GPUS.len());
    let in_partition: Vec<u64> = gpus
        .iter()
        .filter(|g| g.partition_id.is_some_and(|p| p.partition_id == id))
        .map(|g| g.gpu_uid)
        .collect();
    assert_eq!(in_partition, vec![GPUS[1], GPUS[2]]);
    let nodes = client
        .get_compute_node_info_list(nmx::GetComputeNodeInfoListRequest {
            context: None,
            loc_list: vec![],
            gateway_id: "nico".into(),
        })
        .await
        .unwrap()
        .node_info_list;
    assert_eq!(nodes.len(), 2);

    client
        .delete_partition(nmx::DeletePartitionRequest {
            context: None,
            partition_id: Some(nmx::PartitionId { partition_id: id }),
            gateway_id: "nico".into(),
            name: String::new(),
        })
        .await
        .unwrap();
    assert!(list(&mut client).await.is_empty());
}

#[tokio::test]
async fn resource_exhaustion_reaches_the_monitor_as_the_nmx_c_return_code() {
    let mut client = nmxc_client(RmsMockConfig {
        nvlink_max_multicast_groups_limit: 4,
        ..RmsMockConfig::default()
    })
    .await;

    let error = client
        .create_partition(create_request("p1", &GPUS[..2], 5))
        .await
        .unwrap_err();
    assert!(error.is_nmx_resource_exhausted(), "{error}");

    // The monitor's fallback: the same create with no multicast groups.
    client
        .create_partition(create_request("p1", &GPUS[..2], 0))
        .await
        .unwrap();
}
