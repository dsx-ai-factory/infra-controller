// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use db::TransactionVending as _;
use model::machine::nic_firmware::NicFirmwarePhase;
use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

use super::*;

// Keep the calling bound here: a caller shouldn't need to repeat the DbReader bound.
async fn occupied_hosts(db: &mut impl AsDbReader) -> db::DatabaseResult<HashSet<HostMachineId>> {
    in_progress(db).await
}

// Even after a failed workflow releases its artifacts, the host occupies an update slot
// until it leaves the NIC firmware state.
#[crate::sqlx_test]
async fn failed_workflow_occupies_its_host_until_state_departure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host: HostMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [17; 32],
        MachineType::Host,
    )
    .try_into()?;
    let mut operation = model::test_support::nic_firmware::operation();
    operation.phase = NicFirmwarePhase::Failed {
        reason: "settled failure after original lockdown readback".into(),
    };
    operation.validate()?;
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &host.into(),
        ManagedHostState::NicFirmwareUpdating { operation },
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    assert_eq!(occupied_hosts(txn.as_mut()).await?, HashSet::from([host]));
    txn.commit().await?;
    sqlx::query("UPDATE machines SET controller_state = $2 WHERE id = $1")
        .bind(host)
        .bind(sqlx::types::Json(ManagedHostState::Ready))
        .execute(&pool)
        .await?;
    let mut txn = pool.txn_begin().await?;
    assert!(occupied_hosts(txn.as_mut()).await?.is_empty());
    txn.commit().await?;
    Ok(())
}

// An idle update can appear in both reads while flashing, then only in the
// idle read during rediscovery. Both hosts still reserve a slot.
#[crate::sqlx_test]
async fn idle_updates_reserve_one_slot_per_host(pool: sqlx::PgPool) -> db::DatabaseResult<()> {
    let mut txn = pool.txn_begin().await?;
    let mut expected = HashSet::new();
    for (serial, state) in [
        (
            18,
            ManagedHostState::NicFirmwareUpdating {
                operation: model::test_support::nic_firmware::operation(),
            },
        ),
        (
            19,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForDiscovery,
            },
        ),
    ] {
        let id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [serial; 32],
            MachineType::Host,
        );
        let host = HostMachineId::try_from(id).expect("fixture is a host");
        db::machine::create(
            &mut txn,
            None,
            &id,
            state,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        db::nic_firmware::baseline::update(&mut txn, host, |baseline| {
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        })
        .await?;
        expected.insert(host);
    }
    assert_eq!(occupied_hosts(&mut txn).await?, expected);
    Ok(())
}
