// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use carbide_uuid::rack::{RackId, RackProfileId};
use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
use model::expected_rack::ExpectedRack;
use model::machine::ManagedHostState;
use model::rack::{MaintenanceScope, RackConfig};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::TransactionVending as _;

#[crate::sqlx_test]
async fn rack_id_length_preserves_expected_machine_and_discovery_writes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    super::migrate_before(&pool, 20261215152308).await;
    let mut predecessor = pool.acquire().await?;
    let (expected_machine_id, machine_id, rack_id) =
        create_inventory(&mut predecessor, 64, 1).await?;
    // Prepared queries projecting the old width cannot be reused after this DDL.
    predecessor.close().await?;

    let mut migration = pool.txn_begin().await?;
    sqlx::raw_sql(include_str!(
        "../../migrations/20261215152308_expand_rack_id_length.sql"
    ))
    .execute(migration.as_mut())
    .await?;
    migration.commit().await?;

    assert_persisted_rack_id(&pool, expected_machine_id, &machine_id, &rack_id).await?;

    // Cover the reported length and the expected-rack storage limit.
    let mut connection = pool.acquire().await?;
    for (length, fixture) in [(72, 2), (128, 3)] {
        let (expected_machine_id, machine_id, rack_id) =
            create_inventory(&mut connection, length, fixture).await?;
        assert_persisted_rack_id(&pool, expected_machine_id, &machine_id, &rack_id).await?;
        assert_maintenance_action(&mut connection, &rack_id).await?;
    }
    Ok(())
}

async fn create_inventory(
    connection: &mut PgConnection,
    length: usize,
    fixture: u8,
) -> Result<(Uuid, MachineId, RackId), Box<dyn std::error::Error>> {
    let rack_id = RackId::new(format!("rack-{}z", "x".repeat(length - 6)));
    let machine_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [fixture; 32],
        MachineType::Host,
    );
    let expected_machine_id = Uuid::from_u128(fixture.into());
    crate::expected_rack::create(
        connection,
        &ExpectedRack {
            rack_id: rack_id.clone(),
            rack_profile_id: RackProfileId::new("NVL72"),
            ..Default::default()
        },
    )
    .await?;

    let mut txn = crate::Transaction::begin_inner(connection).await?;
    crate::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: Some(expected_machine_id),
            bmc_mac_address: format!("02:00:00:00:00:{fixture:02x}").parse()?,
            data: ExpectedMachineData {
                serial_number: format!("host-{fixture}"),
                rack_id: Some(rack_id.clone()),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut txn = crate::Transaction::begin_inner(connection).await?;
    let expected_machine = crate::expected_machine::find_by_id(&mut *txn, expected_machine_id)
        .await?
        .expect("expected machine exists");
    crate::machine::create(
        txn.as_mut(),
        None,
        &machine_id,
        ManagedHostState::Ready,
        Some(&expected_machine.data),
        2,
    )
    .await?;
    let discovered_rack_id = expected_machine
        .data
        .rack_id
        .as_ref()
        .expect("rack ID exists");
    let expected_rack = crate::expected_rack::find_by_rack_id(&mut *txn, discovered_rack_id)
        .await?
        .expect("expected rack exists");
    crate::rack::create_from_expected(txn.as_mut(), &expected_rack, &RackConfig::default()).await?;
    txn.commit().await?;
    Ok((expected_machine_id, machine_id, rack_id))
}

async fn assert_persisted_rack_id(
    pool: &PgPool,
    expected_machine_id: Uuid,
    machine_id: &MachineId,
    rack_id: &RackId,
) -> Result<(), sqlx::Error> {
    let (expected, machine, rack): (RackId, RackId, RackId) = sqlx::query_as(
        "SELECT em.rack_id, m.rack_id, r.id
         FROM expected_machines em
         JOIN machines m ON m.rack_id = em.rack_id
         JOIN racks r ON r.id = em.rack_id
         WHERE em.id = $1 AND m.id = $2",
    )
    .bind(expected_machine_id)
    .bind(machine_id)
    .fetch_one(pool)
    .await?;
    assert_eq!(&expected, rack_id);
    assert_eq!(&machine, rack_id);
    assert_eq!(&rack, rack_id);
    Ok(())
}

async fn assert_maintenance_action(
    connection: &mut PgConnection,
    rack_id: &RackId,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            requested_at: Some("2026-12-15T12:00:00Z".parse()?),
            ..Default::default()
        }),
        ..Default::default()
    };
    let action_id = crate::rack::update(&mut *connection, rack_id, &config)
        .await?
        .config
        .maintenance_requested
        .and_then(|scope| scope.action_id)
        .expect("maintenance action exists");
    let action_rack_id: RackId = sqlx::query_scalar("SELECT rack_id FROM cm_actions WHERE id = $1")
        .bind(action_id)
        .fetch_one(connection)
        .await?;
    assert_eq!(&action_rack_id, rack_id);
    Ok(())
}
