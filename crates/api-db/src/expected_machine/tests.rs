/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use model::expected_machine::{
    BmcIpAllocationType, ExpectedInterface, ExpectedInterfaceIpAllocation, ExpectedMachineData,
    HostDpuPolicy, HostLifecycleProfile,
};
use model::metadata::Metadata;
use sqlx::Connection;

use super::*;
use crate::TransactionVending as _;

/// A batch must lock every requested row before doing address work. A missing
/// ID could otherwise be inserted and locked by DHCP after the batch has taken
/// an allocator lock. Repeated existing IDs still describe one lock target.
#[crate::sqlx_test]
async fn batch_lock_rejects_missing_ids(pool: sqlx::PgPool) -> Result<(), DatabaseError> {
    let existing = Uuid::from_u128(1);
    let missing = Uuid::from_u128(2);
    let mut txn = pool.txn_begin().await?;
    let query = "INSERT INTO expected_machines
        (id, serial_number, bmc_mac_address, bmc_username, bmc_password)
        VALUES ($1, 'batch-lock', '02:00:00:00:01:01', '', '')";
    sqlx::query(query)
        .bind(existing)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    // Compare identities, not row counts: duplicate requested IDs are allowed.
    lock_batch_for_update(&mut txn, &[existing, existing]).await?;
    let error = lock_batch_for_update(&mut txn, &[existing, missing])
        .await
        .expect_err("the batch must reject an unlocked target before returning");
    assert!(
        matches!(error, DatabaseError::NotFoundError { kind: "expected_machine", id } if id == missing.to_string())
    );
    txn.rollback().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn expected_machine_queries_survive_alter_bmc_password_and_bmc_username_columns(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    crate::migrations::migrate_before(&pool, 20261117120322).await;

    sqlx::raw_sql(
        "INSERT INTO expected_machines (id, serial_number, bmc_mac_address, bmc_username, bmc_password)
         VALUES (gen_random_uuid(), 'existing-machine', '01:00:00:03:02:01', repeat('u', 16), repeat('p', 20));",
    )
    .execute(&pool)
    .await?;

    let snapshot = "SELECT to_jsonb(expected_machines) FROM expected_machines ORDER BY id";
    let before: Vec<serde_json::Value> = sqlx::query_scalar(snapshot).fetch_all(&pool).await?;
    sqlx::raw_sql(include_str!(
        "../../migrations/20261117120322_expected_machine_bmc_password_length.sql"
    ))
    .execute(&pool)
    .await?;
    let after: Vec<serde_json::Value> = sqlx::query_scalar(snapshot).fetch_all(&pool).await?;
    assert_eq!(after, before);

    let interface_mac: MacAddress = "01:00:00:03:02:01".parse()?;
    let mut txn = pool.txn_begin().await?;

    let mut expected_machine = find_by_bmc_mac_address(&mut *txn, interface_mac)
        .await?
        .unwrap();
    update_bmc_credentials(
        &mut expected_machine,
        &mut txn,
        "u".repeat(255),
        "p".repeat(255),
    )
    .await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    let expected_machine_check = find_by_bmc_mac_address(&mut *txn, interface_mac)
        .await?
        .unwrap();
    txn.commit().await?;

    assert_eq!(expected_machine_check.data.bmc_username, "u".repeat(255));
    assert_eq!(expected_machine_check.data.bmc_password, "p".repeat(255));

    for (username, password) in [
        ("u".repeat(256), "p".repeat(255)),
        ("u".repeat(255), "p".repeat(256)),
    ] {
        let mut txn = pool.txn_begin().await?;
        let err = update_bmc_credentials(&mut expected_machine, &mut txn, username, password).await;
        assert!(err.is_err());
        let Err(err) = err else {
            panic!("Should be an Err")
        };
        let crate::DatabaseError::Sqlx(err) = err else {
            panic!("Should be DatabaseError::Sqlx")
        };
        assert_eq!(
            err.source
                .as_database_error()
                .and_then(|e| e.code())
                .as_deref(),
            Some("22001")
        );
        txn.commit().await?;
    }

    Ok(())
}

#[crate::sqlx_test]
async fn expected_machine_queries_survive_added_columns(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut api_connection = pool.acquire().await?;
    exercise_expected_machine_queries(&mut api_connection).await?;
    assert!(api_connection.cached_statements_size() > 0);

    // Keep the API's prepared statements while another connection applies DDL.
    let mut migration = pool.txn_begin().await?;
    sqlx::raw_sql(
        "SET LOCAL lock_timeout = '5s';
         ALTER TABLE expected_machines ADD COLUMN test_added_column text;",
    )
    .execute(&mut *migration)
    .await?;
    migration.commit().await?;

    exercise_expected_machine_queries(&mut api_connection).await?;
    Ok(())
}

#[crate::sqlx_test]
async fn expected_machine_delete_lookup_reports_the_selected_identifier(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let stored_mac: MacAddress = "02:00:00:00:01:01".parse()?;
    sqlx::query(
        "INSERT INTO expected_machines (id, serial_number, bmc_mac_address, bmc_username, bmc_password)
         VALUES (gen_random_uuid(), 'delete-lookup', $1, '', '')",
    )
    .bind(stored_mac)
    .execute(&mut *txn)
    .await?;

    let missing_id = Uuid::new_v4();
    let missing_mac: MacAddress = "02:00:00:00:01:02".parse()?;
    for (scenario, id, mac, expected) in [
        (
            "missing UUID with an existing MAC",
            Some(missing_id),
            stored_mac,
            missing_id.to_string(),
        ),
        ("missing MAC", None, missing_mac, missing_mac.to_string()),
    ] {
        let error = find_mac_for_delete(
            &mut txn,
            &ExpectedMachineRequest {
                id,
                bmc_mac_address: Some(mac),
            },
        )
        .await
        .expect_err(scenario);
        assert!(
            matches!(&error, DatabaseError::NotFoundError { kind: "expected_machine", id } if id == &expected),
            "{scenario}: {error}"
        );
    }
    Ok(())
}

/// Reject a selector-less delete even while another transaction holds the writer lock.
#[crate::sqlx_test]
async fn expected_machine_delete_validates_selector_before_lock(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut writer = pool.txn_begin().await?;
    sqlx::query("LOCK TABLE expected_machines IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await?;

    // A lock-first regression should return a database error rather than hang.
    let mut reader = pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(&mut *reader)
        .await?;
    let error = find_mac_for_delete(
        &mut reader,
        &ExpectedMachineRequest {
            id: None,
            bmc_mac_address: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, DatabaseError::InvalidArgument(_)),
        "{error}"
    );
    Ok(())
}

/// Separates ordinary interface records from the two kinds of actual inventory,
/// including when an explored interface also has an unrelated address.
#[crate::sqlx_test]
async fn expected_machine_actual_inventory_lookup(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_uuid::machine::{MachineIdSource, MachineInterfaceId, MachineType};
    use carbide_uuid::network::NetworkSegmentId;
    use model::allocation_type::AllocationType;

    let mut txn = pool.txn_begin().await?;
    let segment_id: NetworkSegmentId = sqlx::query_scalar(
        "INSERT INTO network_segments (name, version)
         VALUES ('actual-inventory', 'V1-T0') RETURNING id",
    )
    .fetch_one(&mut *txn)
    .await?;
    let machine_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x55; 32],
        MachineType::Host,
    );
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}')")
        .bind(machine_id)
        .execute(&mut *txn)
        .await?;

    let noncandidate: MacAddress = "00:11:22:33:44:50".parse()?;
    let mut blocking = Vec::new();
    for (name, suffix, has_machine, has_endpoint, second_address) in [
        // An allocated address alone is not explored inventory.
        ("address only", 51, false, false, false),
        // An explored endpoint blocks even before a Machine is linked.
        ("explored only", 52, false, true, false),
        // A machine link suffices without an explored endpoint.
        ("machine only", 53, true, false, false),
        // An unrelated second address cannot hide the explored address.
        ("explored with second address", 54, false, true, true),
    ] {
        let mac = MacAddress::new([0, 0x11, 0x22, 0x33, 0x44, suffix]);
        let interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                (machine_id, segment_id, mac_address, hostname, primary_interface, association_type)
             VALUES ($1, $2, $3, $4, false, $5::association_type) RETURNING id",
        )
        .bind(has_machine.then_some(machine_id))
        .bind(segment_id)
        .bind(mac)
        .bind(format!("actual-inventory-{suffix}"))
        .bind(if has_machine { "Machine" } else { "None" })
        .fetch_one(&mut *txn)
        .await?;
        let address = IpAddr::from([192, 0, 2, suffix]);
        crate::machine_interface_address::insert(
            &mut txn,
            interface_id,
            address,
            AllocationType::Dhcp,
        )
        .await?;
        if has_endpoint {
            sqlx::query(
                "INSERT INTO explored_endpoints (address, exploration_report, version)
                 VALUES ($1, '{}', 'v1')",
            )
            .bind(address)
            .execute(&mut *txn)
            .await?;
        }
        if second_address {
            crate::machine_interface_address::insert(
                &mut txn,
                interface_id,
                "2001:db8::55".parse()?,
                AllocationType::Dhcp,
            )
            .await?;
        }
        let expected = if has_endpoint || has_machine {
            blocking.push(mac);
            vec![mac]
        } else {
            Vec::new()
        };
        assert_eq!(
            find_macs_with_actual_inventory(&mut *txn, &[noncandidate, mac]).await?,
            expected,
            "{name}",
        );
    }
    // The explored-only MAC also belongs to a machine on another segment.
    // That second matching interface must not produce a duplicate blocker.
    sqlx::query(
        "WITH segment AS (
             INSERT INTO network_segments (name, version)
             VALUES ('second-actual-inventory-segment', 'V1-T0') RETURNING id
         )
         INSERT INTO machine_interfaces
             (machine_id, segment_id, mac_address, hostname, primary_interface, association_type)
         SELECT $1, id, $2, 'another-actual-inventory-interface', false, 'Machine'::association_type
         FROM segment",
    )
    .bind(machine_id)
    .bind(blocking[0])
    .execute(&mut *txn)
    .await?;
    // Reverse and repeat candidates to verify result order is independent of input.
    let candidates = blocking
        .iter()
        .rev()
        .chain(&blocking)
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(
        find_macs_with_actual_inventory(&mut *txn, &candidates).await?,
        blocking
    );
    Ok(())
}

async fn exercise_expected_machine_queries(
    connection: &mut PgConnection,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = crate::Transaction::begin_inner(&mut *connection).await?;
    let id = Uuid::new_v4();
    let rack_id = RackId::new("projection-rack");
    let interface_mac: MacAddress = "02:00:00:00:01:02".parse()?;
    let expected = ExpectedMachine {
        id: Some(id),
        bmc_mac_address: "02:00:00:00:01:01".parse()?,
        data: ExpectedMachineData {
            server_name: Some("projection-name".to_string()),
            replace_dpu_loopbacks: false,
            bmc_username: "test-user".to_string(),
            bmc_password: "test-password".to_string(),
            serial_number: "projection-machine".to_string(),
            fallback_dpu_serial_numbers: vec!["projection-dpu".to_string()],
            sku_id: Some("projection-sku".to_string()),
            metadata: Metadata {
                name: "expected machine".to_string(),
                description: "populated projection fixture".to_string(),
                labels: HashMap::from([("location".to_string(), "rack-1".to_string())]),
            },
            interfaces: vec![
                ExpectedInterface {
                    mac_address: Some(interface_mac),
                    physical_ifname: Some("C1-1-L1".to_string()),
                    logical_ifname: Some("rail0".to_string()),
                    ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
                    fixed_ip: Some("192.0.2.11".parse()?),
                    fixed_mask: Some("255.255.255.0".to_string()),
                    fixed_gateway: Some("192.0.2.1".parse()?),
                    primary: Some(true),
                    ..Default::default()
                },
                ExpectedInterface {
                    physical_ifname: Some("C1-1-L2".to_string()),
                    logical_ifname: Some("rail1".to_string()),
                    ..Default::default()
                },
            ],
            rack_id: Some(rack_id.clone()),
            default_pause_ingestion_and_poweron: Some(true),
            dpf_enabled: Some(false),
            bmc_ip_address: Some("192.0.2.10".parse()?),
            bmc_retain_credentials: Some(true),
            dpu_policy: HostDpuPolicy::Nic,
            bmc_ip_allocation: BmcIpAllocationType::Fixed,
            host_lifecycle_profile: HostLifecycleProfile {
                disable_lockdown: Some(true),
                retain_hbn_config_on_boot: Some(true),
            },
        },
    };
    assert_machine(&create(&mut txn, expected.clone()).await?, &expected);

    // A missing UUID must not redirect the write to the machine with the supplied MAC.
    let missing_id = Uuid::new_v4();
    let mut replacement = expected.clone();
    replacement.id = Some(missing_id);
    replacement.data.serial_number = "replacement".into();
    let error = update(&mut txn, &replacement)
        .await
        .expect_err("the supplied UUID does not exist");
    assert!(
        matches!(&error, DatabaseError::NotFoundError { kind: "expected_machine", id } if id == &missing_id.to_string()),
        "expected a missing machine for {missing_id}, got {error}"
    );

    for found in [
        find_by_bmc_mac_address(&mut *txn, expected.bmc_mac_address).await?,
        find_by_id(&mut *txn, id).await?,
        find_by_interface_mac_address(&mut txn, interface_mac).await?,
        find_for_update(
            &mut txn,
            &ExpectedMachineRequest {
                id: Some(id),
                bmc_mac_address: None,
            },
        )
        .await?,
        find_for_update(
            &mut txn,
            &ExpectedMachineRequest {
                id: None,
                bmc_mac_address: Some(expected.bmc_mac_address),
            },
        )
        .await?,
    ] {
        assert_machine(&found.expect("the expected machine exists"), &expected);
    }

    for found in [
        find_all(&mut *txn).await?,
        find_all_for_replace(&mut txn).await?,
        find_all_by_rack_id(&mut txn, &rack_id).await?,
    ] {
        assert_eq!(found.len(), 1);
        assert_machine(&found[0], &expected);
    }
    let found = find_many_by_bmc_mac_address(&mut txn, &[expected.bmc_mac_address]).await?;
    assert_eq!(found.len(), 1);
    assert_machine(&found[&expected.bmc_mac_address], &expected);

    // Roll back the fixture and locks, but retain the cached statements.
    txn.rollback().await?;
    Ok(())
}

fn assert_machine(actual: &ExpectedMachine, expected: &ExpectedMachine) {
    assert_eq!(actual.id, expected.id);
    assert_eq!(actual.bmc_mac_address, expected.bmc_mac_address);
    let actual = &actual.data;
    let expected = &expected.data;
    assert_eq!(actual.bmc_username, expected.bmc_username);
    assert_eq!(actual.bmc_password, expected.bmc_password);
    assert_eq!(actual.serial_number, expected.serial_number);
    assert_eq!(
        actual.fallback_dpu_serial_numbers,
        expected.fallback_dpu_serial_numbers
    );
    assert_eq!(actual.metadata, expected.metadata);
    assert_eq!(actual.sku_id, expected.sku_id);
    assert_eq!(actual.interfaces, expected.interfaces);
    assert_eq!(actual.rack_id, expected.rack_id);
    assert_eq!(
        actual.default_pause_ingestion_and_poweron,
        expected.default_pause_ingestion_and_poweron
    );
    assert_eq!(actual.dpf_enabled, expected.dpf_enabled);
    assert_eq!(actual.bmc_ip_address, expected.bmc_ip_address);
    assert_eq!(
        actual.bmc_retain_credentials,
        expected.bmc_retain_credentials
    );
    assert_eq!(actual.dpu_policy, expected.dpu_policy);
    assert_eq!(actual.bmc_ip_allocation, expected.bmc_ip_allocation);
    assert_eq!(
        actual.host_lifecycle_profile,
        expected.host_lifecycle_profile
    );
}
