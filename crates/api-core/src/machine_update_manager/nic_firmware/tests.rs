// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use db::TransactionVending as _;
use model::machine::nic_firmware::initial::NicFirmwarePreparation;
use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
use model::machine_update_module::AUTOMATIC_HOST_REPROVISION_INITIATOR;

use super::*;

// Keep the calling bound here: a caller shouldn't need to repeat the DbReader bound.
async fn occupied_hosts(db: &mut impl AsDbReader) -> db::DatabaseResult<HashSet<HostMachineId>> {
    in_progress(db).await
}

// A tenant handoff can stay blocked after lockdown is restored. Another host
// can then use the site's only slot. Other purposes keep their reservation.
#[crate::sqlx_test]
async fn failed_tenant_handoff_releases_capacity_after_lockdown_readback(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host: HostMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [17; 32],
        MachineType::Host,
    )
    .try_into()?;
    let peer: HostMachineId = model::test_support::machine_snapshot::host_machine_id().into();
    let mut operation = model::test_support::nic_firmware::operation();
    let failed = NicFirmwarePhase::Failed {
        reason: "settled failure after original lockdown readback".into(),
    };
    let instance_id = InstanceId::new();
    let handoff = NicFirmwarePurpose::Allocation {
        instance_id,
        current_cards: Some(vec![]),
    };
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &host.into(),
        ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware {
                instance_id,
                preparation: NicFirmwarePreparation::awaiting_inventory(chrono::Utc::now()),
            },
        },
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    // The host request lends this machine its slot before the NIC operation starts.
    db::host_machine_update::trigger_host_reprovisioning_request(&mut txn, "operator", &host)
        .await?;
    for (case, purpose, phase, occupies_slot) in [
        // Existing provider and pre-enrollment operations still reserve the host on failure.
        (
            "provider failure",
            operation.purpose.clone(),
            failed.clone(),
            true,
        ),
        (
            "older allocation failure",
            NicFirmwarePurpose::Allocation {
                instance_id,
                current_cards: None,
            },
            failed.clone(),
            true,
        ),
        // Even a known failure can still require a lockdown command and readback.
        (
            "tenant lockdown recovery",
            handoff.clone(),
            NicFirmwarePhase::RestoringLockdown {
                target_index: 0,
                failure: Some("tenant firmware update failed".into()),
            },
            true,
        ),
        ("settled tenant handoff", handoff, failed, false),
    ] {
        operation.purpose = purpose;
        operation.phase = phase;
        operation.validate()?;
        db::machine::update_state(
            &mut txn,
            &host,
            &ManagedHostState::NicFirmwareUpdating {
                operation: operation.clone(),
            },
        )
        .await?;
        assert_eq!(
            occupied_hosts(txn.as_mut()).await?.contains(&host),
            occupies_slot,
            "{case}: manager snapshot"
        );
        let reprovisioning = db::machine::get_host_reprovisioning_machines(&mut txn).await?;
        assert_eq!(
            reprovisioning.iter().any(|m| m.id == host),
            occupies_slot,
            "{case}: queued host reprovision"
        );
        // An empty earlier count makes the admission transaction prove its own live read.
        let peer_has_slot =
            db::nic_firmware::initial_capacity::has_slot(&mut txn, peer, 1, &HashSet::new(), false)
                .await?;
        assert_eq!(
            peer_has_slot, !occupies_slot,
            "{case}: another host's admission"
        );
    }
    let saved = db::machine::find_one(&mut txn, &host, Default::default())
        .await?
        .unwrap();
    assert!(
        matches!(saved.host_reprovision_requested, Some(request) if request.initiator == "operator" && request.started_at.is_none())
    );

    // A started reprovision still consumes the slot even on the parked host.
    db::machine::update_host_reprovision_start_time(&host, &mut txn).await?;
    assert!(
        db::machine::get_host_reprovisioning_machines(&mut txn)
            .await?
            .iter()
            .any(|m| m.id == host)
    );
    assert!(
        !db::nic_firmware::initial_capacity::has_slot(&mut txn, peer, 1, &HashSet::new(), false)
            .await?
    );

    // Automatic host reprovisioning can consider assigned machines. It must
    // leave the blocked tenant's host alone even after its earlier request clears.
    db::host_machine_update::clear_host_reprovisioning_request(&mut txn, &host).await?;
    assert!(
        !db::host_machine_update::try_trigger_host_reprovisioning_request(
            &mut txn,
            AUTOMATIC_HOST_REPROVISION_INITIATOR,
            &host
        )
        .await?
    );
    db::machine::update_state(&mut txn, &host, &ManagedHostState::Ready).await?;
    assert!(occupied_hosts(txn.as_mut()).await?.is_empty());

    // An allocation can win controller pickup after the manager queues a host
    // reprovision. That request still needs its reserved slot on release.
    assert!(
        db::host_machine_update::try_trigger_host_reprovisioning_request(
            &mut txn,
            AUTOMATIC_HOST_REPROVISION_INITIATOR,
            &host,
        )
        .await?
    );
    db::machine::update_state(
        &mut txn,
        &host,
        &ManagedHostState::NicFirmwareUpdating { operation },
    )
    .await?;
    assert!(
        db::machine::get_host_reprovisioning_machines(&mut txn)
            .await?
            .iter()
            .any(|m| m.id == host)
    );
    assert!(
        !db::nic_firmware::initial_capacity::has_slot(&mut txn, peer, 1, &HashSet::new(), false)
            .await?
    );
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
