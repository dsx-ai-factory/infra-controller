// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};
use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
use model::expected_power_shelf::ExpectedPowerShelf;
use model::expected_rack::ExpectedRack;
use model::expected_switch::ExpectedSwitch;
use model::firmware_baseline::FirmwareBaselineScope;
use model::machine::ManagedHostState;
use model::power_shelf::{NewPowerShelf, PowerShelfConfig};
use model::rack::{MaintenanceScope, RackConfig};
use model::rack_type::RackCapabilityType;
use model::switch::{NewSwitch, SwitchConfig};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::TransactionVending as _;

const FIRST_MIGRATION: i64 = 20261215152308;
const MIGRATIONS: [&str; 8] = [
    include_str!("../../migrations/20261215152308_expand_expected_machine_rack_id_length.sql"),
    include_str!("../../migrations/20261215152309_expand_machine_rack_id_length.sql"),
    include_str!("../../migrations/20261215152310_expand_rack_id_length.sql"),
    include_str!("../../migrations/20261215152311_expand_firmware_baseline_rack_id_length.sql"),
    include_str!("../../migrations/20261215152312_expand_expected_switch_rack_id_length.sql"),
    include_str!("../../migrations/20261215152313_expand_switch_rack_id_length.sql"),
    include_str!("../../migrations/20261215152314_expand_expected_power_shelf_rack_id_length.sql"),
    include_str!("../../migrations/20261215152315_expand_power_shelf_rack_id_length.sql"),
];

#[crate::sqlx_test]
async fn rack_id_length_preserves_expected_machine_and_discovery_writes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    super::migrate_before(&pool, FIRST_MIGRATION).await;
    let mut predecessor = pool.acquire().await?;
    let (expected_machine_id, machine_id, rack_id) =
        create_inventory(&mut predecessor, 64, 1).await?;
    // Prepared queries projecting the old width cannot be reused after this DDL.
    predecessor.close().await?;

    apply_migrations(pool.clone()).await?;

    assert_persisted_rack_id(&pool, expected_machine_id, &machine_id, &rack_id).await?;

    // Cover the reported length and the expected-rack storage limit.
    let mut connection = pool.acquire().await?;
    for (length, fixture) in [(72, 2), (128, 3)] {
        let (expected_machine_id, machine_id, rack_id) =
            create_inventory(&mut connection, length, fixture).await?;
        assert_persisted_rack_id(&pool, expected_machine_id, &machine_id, &rack_id).await?;
        assert_maintenance_action(&mut connection, &rack_id).await?;
        assert_firmware_baseline_assignment(&mut connection, &rack_id).await?;
        assert_switch_and_power_shelf(&mut connection, &rack_id, fixture).await?;
    }
    Ok(())
}

#[crate::sqlx_test]
async fn rack_id_length_waits_for_machine_then_expected_machine_reader(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    super::migrate_before(&pool, FIRST_MIGRATION).await;
    // Instance allocation locks Machine rows, then reads expected machines.
    let mut allocation = pool.txn_begin().await?;
    sqlx::query("SELECT id FROM machines FOR UPDATE")
        .execute(allocation.as_mut())
        .await?;
    let migration = tokio::spawn(apply_migrations(pool.clone()));
    wait_for_lock_waiter(&pool, "machines").await?;

    sqlx::query("SELECT id FROM expected_machines")
        .execute(allocation.as_mut())
        .await?;
    allocation.commit().await?;
    migration.await??;
    Ok(())
}

async fn apply_migrations(pool: PgPool) -> crate::DatabaseResult<()> {
    for migration in MIGRATIONS {
        let mut txn = pool.txn_begin().await?;
        sqlx::raw_sql(migration)
            .execute(txn.as_mut())
            .await
            .map_err(|error| crate::DatabaseError::query("rack ID length migration", error))?;
        txn.commit().await?;
    }
    Ok(())
}

async fn wait_for_lock_waiter(pool: &PgPool, table: &str) -> Result<(), sqlx::Error> {
    for _ in 0..500 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted AND relation = $1::regclass)",
        )
        .bind(table)
        .fetch_one(pool)
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no transaction waited for a lock on {table}");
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

async fn assert_firmware_baseline_assignment(
    connection: &mut PgConnection,
    rack_id: &RackId,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = crate::Transaction::begin_inner(connection).await?;
    let baseline = crate::firmware_baseline::insert(
        txn.as_mut(),
        crate::firmware_baseline::NewFirmwareBaseline {
            content_sha256: "sha256",
            product: "gb200",
            milestone: "rack-id-length",
            manifest: "{}",
        },
    )
    .await?;
    let scope = FirmwareBaselineScope::Rack(rack_id.clone());
    let assignment = crate::firmware_baseline::assign(
        txn.as_mut(),
        &scope,
        &RackCapabilityType::Compute,
        &baseline.id,
    )
    .await?;
    assert_eq!(assignment.scope, scope);
    txn.commit().await?;
    Ok(())
}

async fn assert_switch_and_power_shelf(
    connection: &mut PgConnection,
    rack_id: &RackId,
    fixture: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let switch_mac = format!("02:00:00:00:01:{fixture:02x}").parse()?;
    let power_shelf_mac = format!("02:00:00:00:02:{fixture:02x}").parse()?;
    let mut txn = crate::Transaction::begin_inner(connection).await?;
    crate::expected_switch::create(
        &mut txn,
        ExpectedSwitch {
            bmc_mac_address: switch_mac,
            serial_number: format!("switch-{fixture}"),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;
    // Switch and Power Shelf discovery copy the expected rack ID onto the new row.
    crate::switch::create(
        txn.as_mut(),
        &NewSwitch {
            id: SwitchId::new(SwitchIdSource::Tpm, [fixture; 32], SwitchType::NvLink),
            config: SwitchConfig {
                name: format!("switch-{fixture}"),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: Some(switch_mac),
            metadata: None,
            rack_id: Some(rack_id.clone()),
            slot_number: None,
            tray_index: None,
        },
    )
    .await?;
    crate::expected_power_shelf::create(
        txn.as_mut(),
        ExpectedPowerShelf {
            bmc_mac_address: power_shelf_mac,
            serial_number: format!("power-shelf-{fixture}"),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;
    crate::power_shelf::create(
        txn.as_mut(),
        &NewPowerShelf {
            id: PowerShelfId::from(Uuid::from_u128(fixture.into())),
            config: PowerShelfConfig {
                name: format!("power-shelf-{fixture}"),
                capacity: None,
                voltage: None,
            },
            bmc_mac_address: Some(power_shelf_mac),
            metadata: None,
            rack_id: Some(rack_id.clone()),
        },
    )
    .await?;
    let stored: (RackId, RackId, RackId, RackId) = sqlx::query_as(
        "SELECT es.rack_id, s.rack_id, eps.rack_id, ps.rack_id
         FROM expected_switches es
         JOIN switches s ON s.bmc_mac_address = es.bmc_mac_address
         CROSS JOIN expected_power_shelves eps
         JOIN power_shelves ps ON ps.bmc_mac_address = eps.bmc_mac_address
         WHERE es.bmc_mac_address = $1 AND eps.bmc_mac_address = $2",
    )
    .bind(switch_mac)
    .bind(power_shelf_mac)
    .fetch_one(txn.as_mut())
    .await?;
    let expected = rack_id.clone();
    assert_eq!(
        stored,
        (
            expected.clone(),
            expected.clone(),
            expected.clone(),
            expected
        )
    );
    txn.commit().await?;
    Ok(())
}
