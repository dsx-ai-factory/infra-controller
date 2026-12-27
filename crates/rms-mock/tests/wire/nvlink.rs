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

//! The NVLink cluster RPCs: partition lifecycle, the status codes clients
//! branch on, and the GPU and compute-node views that follow partitions.

use librms::protos::rack_manager as rms;
use librms::protos::rack_manager::rack_manager_client::RackManagerClient;
use rms_mock::RmsMockConfig;
use tonic::Code;

use super::common::{serve_with, serve_with_config};

type Client = RackManagerClient<tonic::transport::Channel>;

const GPUS: [u64; 8] = [
    0x1001, 0x1002, 0x1003, 0x1004, 0x1005, 0x1006, 0x1007, 0x1008,
];

fn target() -> Option<rms::NvlinkClusterTarget> {
    Some(rms::NvlinkClusterTarget {
        switch_hosts: vec!["10.0.0.1".to_string()],
        domain: None,
    })
}

async fn client(config: RmsMockConfig) -> Client {
    let url = if config == RmsMockConfig::default() {
        serve_with(vec![]).await
    } else {
        serve_with_config(vec![], config).await
    };
    RackManagerClient::connect(url).await.unwrap()
}

async fn create(
    client: &mut Client,
    name: &str,
    gpus: &[u64],
    limit: u32,
) -> Result<u32, tonic::Status> {
    client
        .create_nvlink_partition(rms::CreateNvlinkPartitionRequest {
            target: target(),
            name: name.to_string(),
            gpu_uids: gpus.to_vec(),
            attributes: Some(rms::NvlinkPartitionAttributes {
                resiliency_mode: 0,
                multicast_groups_limit: limit,
            }),
        })
        .await
        .map(|r| r.into_inner().partition_id)
}

async fn partitions(client: &mut Client) -> Vec<rms::NvlinkPartition> {
    client
        .list_nvlink_partitions(rms::ListNvlinkPartitionsRequest { target: target() })
        .await
        .unwrap()
        .into_inner()
        .partitions
}

#[tokio::test]
async fn a_target_without_switch_hosts_is_rejected() {
    let mut c = client(RmsMockConfig::default()).await;
    let status = c
        .list_nvlink_gpus(rms::ListNvlinkGpusRequest {
            target: Some(rms::NvlinkClusterTarget::default()),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
}

#[tokio::test]
async fn cluster_info_reports_a_non_nil_domain() {
    let mut c = client(RmsMockConfig::default()).await;
    let info = c
        .get_nvlink_cluster_info(rms::GetNvlinkClusterInfoRequest { target: target() })
        .await
        .unwrap()
        .into_inner();
    assert!(!info.domain_id.is_empty());
    assert_ne!(info.domain_id, "00000000-0000-0000-0000-000000000000");
    assert!(!info.components.is_empty());
}

#[tokio::test]
async fn partitions_follow_create_update_and_delete() {
    let mut c = client(RmsMockConfig::default()).await;
    let id = create(&mut c, "p1", &GPUS[..2], 0).await.unwrap();
    assert_ne!(id, 0);

    let listed = partitions(&mut c).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].partition_id, id);
    assert_eq!(listed[0].name, "p1");
    assert_eq!(listed[0].gpu_uids, GPUS[..2]);

    c.add_gpus_to_nvlink_partition(rms::AddGpusToNvlinkPartitionRequest {
        target: target(),
        partition_id: id,
        gpu_uids: vec![GPUS[2]],
    })
    .await
    .unwrap();
    c.remove_gpus_from_nvlink_partition(rms::RemoveGpusFromNvlinkPartitionRequest {
        target: target(),
        partition_id: id,
        gpu_uids: vec![GPUS[0]],
    })
    .await
    .unwrap();
    assert_eq!(partitions(&mut c).await[0].gpu_uids, vec![GPUS[1], GPUS[2]]);

    c.delete_nvlink_partition(rms::DeleteNvlinkPartitionRequest {
        target: target(),
        partition_id: id,
    })
    .await
    .unwrap();
    assert!(partitions(&mut c).await.is_empty());
    let again = c
        .delete_nvlink_partition(rms::DeleteNvlinkPartitionRequest {
            target: target(),
            partition_id: id,
        })
        .await
        .unwrap_err();
    assert_eq!(again.code(), Code::NotFound);
}

#[tokio::test]
async fn create_failures_use_the_documented_status_codes() {
    let mut c = client(RmsMockConfig {
        nvlink_max_multicast_groups_limit: 4,
        ..RmsMockConfig::default()
    })
    .await;
    create(&mut c, "p1", &GPUS[..2], 0).await.unwrap();

    let cases = [
        (
            "name in use",
            create(&mut c, "p1", &GPUS[2..3], 0).await,
            Code::AlreadyExists,
        ),
        (
            "GPU in a partition",
            create(&mut c, "p2", &GPUS[1..3], 0).await,
            Code::InvalidArgument,
        ),
        (
            "unknown GPU",
            create(&mut c, "p3", &[7], 0).await,
            Code::InvalidArgument,
        ),
        (
            "no GPUs",
            create(&mut c, "p4", &[], 0).await,
            Code::InvalidArgument,
        ),
        (
            "no name",
            create(&mut c, "", &GPUS[2..3], 0).await,
            Code::InvalidArgument,
        ),
        (
            "too many multicast groups",
            create(&mut c, "p5", &GPUS[2..3], 5).await,
            Code::ResourceExhausted,
        ),
    ];
    for (case, result, code) in cases {
        assert_eq!(result.unwrap_err().code(), code, "{case}");
    }
    // The fallback a client makes after RESOURCE_EXHAUSTED works.
    create(&mut c, "p5", &GPUS[2..3], 0).await.unwrap();
}

#[tokio::test]
async fn gpus_and_compute_nodes_follow_partitions() {
    let mut c = client(RmsMockConfig::default()).await;
    let id = create(&mut c, "p1", &[GPUS[0], GPUS[5]], 0).await.unwrap();

    let gpus = c
        .list_nvlink_gpus(rms::ListNvlinkGpusRequest { target: target() })
        .await
        .unwrap()
        .into_inner()
        .gpus;
    assert_eq!(gpus.len(), GPUS.len());
    for gpu in &gpus {
        let expected = [GPUS[0], GPUS[5]].contains(&gpu.gpu_uid).then_some(id);
        assert_eq!(gpu.partition_id, expected, "GPU {:#x}", gpu.gpu_uid);
    }

    let nodes = c
        .list_nvlink_compute_nodes(rms::ListNvlinkComputeNodesRequest { target: target() })
        .await
        .unwrap()
        .into_inner()
        .compute_nodes;
    assert_eq!(nodes.len(), 2);
    assert!(nodes.iter().all(|n| n.partition_ids == vec![id]));
}
