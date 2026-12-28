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

use std::time::Duration;

use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::network::NetworkSegmentId;
use model::dpu_machine_update::DpuMachineUpdate;
use model::hardware_info::{DpuData, HardwareInfo};
use model::machine::{CURRENT_STATE_MODEL_VERSION, DpuMachine, ManagedHostState, ReprovisionState};
use model::test_support::machine_snapshot::{dpu_machine_id, host_machine_id};

use super::record_verified_nic_version;
use crate::{
    ConditionalWrite, ControllerStateNotCurrent, TransactionVending as _, machine, machine_topology,
};

/// Attach the target and its siblings through host data interfaces and start the target's
/// automatic reprovision. Return the DPU snapshot the verifier sees before reading the BMC.
async fn start_automatic_update(
    pool: &sqlx::PgPool,
    target: DpuMachineId,
    siblings: &[DpuMachineId],
    discovery: &HardwareInfo,
) -> eyre::Result<DpuMachine> {
    let host = host_machine_id();
    let mut txn = pool.txn_begin().await?;
    machine::create(
        txn.as_mut(),
        None,
        host.as_machine_id(),
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let segment: NetworkSegmentId = sqlx::query_scalar(
        "INSERT INTO network_segments (name, version) VALUES ('dpu-verification', 'V1-T0') RETURNING id",
    )
    .fetch_one(txn.as_mut())
    .await?;
    for (index, dpu) in std::iter::once(&target).chain(siblings).enumerate() {
        machine::create(
            txn.as_mut(),
            None,
            dpu,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        sqlx::query(
            "INSERT INTO machine_interfaces
                (machine_id, attached_dpu_machine_id, association_type, segment_id,
                 mac_address, primary_interface, hostname)
             VALUES ($1, $2, 'Machine', $3, $4::macaddr, false, 'dpu-verification')",
        )
        .bind(host)
        .bind(dpu)
        .bind(segment)
        .bind(format!("02:00:00:00:00:{index:02x}"))
        .execute(txn.as_mut())
        .await?;
    }
    let automatic_update = DpuMachineUpdate {
        host_machine_id: host.into(),
        dpu_machine_id: target,
        firmware_version: String::new(),
        dpf_managed: false,
    };
    assert!(
        super::trigger_reprovisioning_for_managed_host(txn.as_mut(), &[automatic_update]).await?
    );
    machine::start_dpu_reprovision_on_route(
        txn.as_mut(),
        &target,
        chrono::Utc::now(),
        Some(&ReprovisionState::WaitingForNetworkInstall),
    )
    .await?;
    machine_topology::create_or_update(txn.as_mut(), &target, discovery).await?;
    txn.commit().await?;
    Ok(machine::find_one(pool, &target, Default::default())
        .await?
        .expect("DPU with its original discovery"))
}

/// Verify a BMC readback under the controller's host lock, releasing all locks on rejection.
async fn verify(
    pool: &sqlx::PgPool,
    captured: &DpuMachine,
    verified: &str,
) -> eyre::Result<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let host = host_machine_id();
    let mut txn = pool.txn_begin().await?;
    let current = machine::find_one(txn.as_mut(), &host, Default::default())
        .await?
        .expect("host that owns the reprovisioning DPU");
    assert_eq!(
        machine::lock_controller_state(txn.as_mut(), &host, current.current_version()).await?,
        ConditionalWrite::Applied(())
    );
    let outcome = record_verified_nic_version(&mut txn, &host, captured, verified).await?;
    match outcome {
        ConditionalWrite::Applied(()) => txn.commit().await?,
        ConditionalWrite::NotApplied(_) => txn.rollback().await?,
    }
    Ok(outcome)
}

/// Commit a complete discovery from a writer independent of the BMC verifier.
async fn publish_discovery(
    pool: &sqlx::PgPool,
    id: DpuMachineId,
    discovery: &HardwareInfo,
) -> eyre::Result<()> {
    let mut txn = pool.txn_begin().await?;
    machine_topology::set_topology_update_needed(txn.as_mut(), &id, true).await?;
    machine_topology::create_or_update(txn.as_mut(), &id, discovery).await?;
    txn.commit().await?;
    Ok(())
}

/// A live BMC version can fill an omitted discovery field while the same reprovision owns it.
#[crate::sqlx_test]
async fn live_version_fills_omitted_dpu_firmware(pool: sqlx::PgPool) -> eyre::Result<()> {
    let id = dpu_machine_id(0);
    let mut discovery = HardwareInfo {
        dpu_info: Some(DpuData {
            part_description: "BlueField".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let captured = start_automatic_update(&pool, id, &[], &discovery).await?;
    // Discovery omits the empty string in JSON. The physical DPU must still exist.
    let raw_dpu: serde_json::Value = sqlx::query_scalar(
        "SELECT topology #> '{discovery_data,Info,dpu_info}' FROM machine_topologies WHERE machine_id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(raw_dpu.is_object() && raw_dpu.get("firmware_version").is_none());

    // Discovery removed the DPU while the BMC read was in flight.
    publish_discovery(&pool, id, &HardwareInfo::default()).await?;
    assert_eq!(
        verify(&pool, &captured, "verified").await?,
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[id]).await?;
    assert!(saved[&id].topology.discovery_data.info.dpu_info.is_none());

    // Discovery learned a new part description but still omitted the version.
    // Classic PowerDown also requested another full discovery in the meantime.
    let dpu = discovery.dpu_info.as_mut().unwrap();
    dpu.part_description = "BlueField-3".into();
    dpu.firmware_date = "24.11.2022".into();
    publish_discovery(&pool, id, &discovery).await?;
    machine_topology::set_topology_update_needed(&mut *pool.acquire().await?, &id, true).await?;
    assert_eq!(
        verify(&pool, &captured, "verified").await?,
        ConditionalWrite::Applied(())
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[id]).await?;
    assert!(saved[&id].topology_update_needed);
    let dpu = discovery.dpu_info.as_mut().unwrap();
    dpu.firmware_version = "verified".into();
    dpu.firmware_date.clear();
    assert_eq!(saved[&id].topology.discovery_data.info, discovery);

    let before_refresh = machine::find_one(&pool, &id, Default::default())
        .await?
        .expect("DPU with its verified version");
    assert_eq!(
        before_refresh.reported_nic_firmware_version(),
        Some("verified")
    );
    // The next discovery supplies a date for the verified version. Reading the
    // same version from the BMC must preserve that independently acquired date.
    discovery.dpu_info.as_mut().unwrap().firmware_date = "17.12.2026".into();
    publish_discovery(&pool, id, &discovery).await?;
    assert_eq!(
        verify(&pool, &before_refresh, "verified").await?,
        ConditionalWrite::Applied(())
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[id]).await?;
    assert_eq!(saved[&id].topology.discovery_data.info, discovery);
    assert!(!saved[&id].topology_update_needed);

    // A different version discovered after the snapshot supersedes the pending readback.
    discovery.dpu_info.as_mut().unwrap().firmware_version = "changed".into();
    publish_discovery(&pool, id, &discovery).await?;
    assert_eq!(
        verify(&pool, &before_refresh, "verified").await?,
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );

    // Restart replaces the request even if discovery still matches the captured DPU.
    let before_restart = machine::find_one(&pool, &id, Default::default())
        .await?
        .expect("DPU with its refreshed discovery");
    assert_eq!(
        before_restart.reported_nic_firmware_version(),
        Some("changed")
    );
    machine::restart_dpu_reprovisioning(&mut *pool.acquire().await?, &[&id], true).await?;
    assert_eq!(
        verify(&pool, &before_restart, "verified").await?,
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    machine::update_dpu_reprovision_start_time(&id, &mut *pool.acquire().await?).await?;
    let restarted = machine::find_one(&pool, &id, Default::default())
        .await?
        .expect("restarted DPU");
    assert_eq!(
        restarted.reprovision_requested.unwrap().combined_route,
        Some(ReprovisionState::WaitingForNetworkInstall)
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[id]).await?;
    assert_eq!(saved[&id].topology.discovery_data.info, discovery);
    Ok(())
}

/// Verification retries once an earlier DPU in the same state transition becomes available.
#[crate::sqlx_test]
async fn verification_defers_busy_sibling(pool: sqlx::PgPool) -> eyre::Result<()> {
    let mut dpus = [dpu_machine_id(0), dpu_machine_id(1)];
    dpus.sort_unstable();
    let [lower, target] = dpus;
    let discovery = HardwareInfo {
        dpu_info: Some(DpuData {
            firmware_version: "previous".into(),
            firmware_date: "24.11.2022".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let captured = start_automatic_update(&pool, target, &[lower], &discovery).await?;

    // A public reprovision writer can already own the lower sibling when the
    // higher DPU's BMC read completes. Verification must defer without waiting.
    let mut writer = pool.txn_begin().await?;
    machine::lock_by_id_for_update(writer.as_mut(), &lower.into()).await?;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        verify(&pool, &captured, "verified"),
    )
    .await
    .expect("verification must not wait behind the lower DPU")?;
    assert_eq!(
        outcome,
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[target]).await?;
    assert_eq!(saved[&target].topology.discovery_data.info, discovery);
    writer.commit().await?;

    assert_eq!(
        verify(&pool, &captured, "verified").await?,
        ConditionalWrite::Applied(())
    );
    let saved = machine_topology::find_latest_by_machine_ids(&pool, &[target]).await?;
    assert_eq!(
        saved[&target].topology.discovery_data.info.dpu_info,
        Some(DpuData {
            firmware_version: "verified".into(),
            ..Default::default()
        })
    );
    Ok(())
}
