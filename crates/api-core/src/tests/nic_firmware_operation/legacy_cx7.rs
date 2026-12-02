// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::{MachineIdSource, MachineType};
use model::firmware::FirmwareComponentType;
use model::hardware_dispatch::{HardwareDispatchOwner, MlxAdminCommand};
use model::machine::HostReprovisionState;
use model::machine::nic_firmware::{NicFirmwareBaseline, NicFirmwareBaselineCard};
use rpc::scout_firmware_upgrade::ScoutFirmwareUpgradeTask;

use super::*;

/// The packaged CX7 script selects physical cards from MFT on Scout. An
/// unreturned or repeated task can change the CX7 while a BlueField on the
/// same host retains its prior approval.
#[crate::sqlx_test]
async fn legacy_cx7_delivery_invalidates_only_approved_cx7_cards(pool: sqlx::PgPool) {
    let env = environment(pool).await;
    let id = *create_managed_host(&env).await.id;
    let target = fixtures::target();
    let cx7 = pb::MlxDeviceInfo {
        device_type: "ConnectX-7".into(),
        base_guid: Some("registered-cx7".into()),
        ..device(&target)
    };
    let bluefield = pb::MlxDeviceInfo {
        device_type: "BlueField3".into(),
        pci_name: "0000:02:00.0".into(),
        base_mac: "02:00:00:00:00:02".into(),
        base_guid: Some("registered-bf3".into()),
        ..cx7.clone()
    };
    let approved_at = Utc::now() - chrono::Duration::minutes(2);
    let baseline = NicFirmwareBaseline {
        cards: [&cx7, &bluefield]
            .into_iter()
            .map(|device| NicFirmwareBaselineCard {
                base_guid: device.base_guid.clone(),
                selector: NicFirmwareCardSelector::Mac(device.base_mac.parse().unwrap()),
                resolution: target.resolution.clone(),
                observed_at: approved_at,
                received_at: approved_at,
            })
            .collect(),
        preparation_checked: true,
        ..Default::default()
    };
    let waiting = |component: FirmwareComponentType| {
        let started_at = Utc::now() - chrono::Duration::seconds(1);
        let task = ScoutFirmwareUpgradeTask {
            upgrade_task_id: format!("legacy-{component}"),
            component_type: component.to_string(),
            target_version: "2.0".into(),
            script: Some(rpc::scout_firmware_upgrade::FileArtifact {
                url: format!(
                    "http://pxe.test/scout-firmware-scripts/nvidia/dgxh100/{}/upgrade.sh",
                    component.to_string().to_lowercase()
                ),
                sha256: "ab".repeat(32),
            }),
            file_artifacts: vec![rpc::scout_firmware_upgrade::FileArtifact {
                url: "http://pxe.test/firmware.bin".into(),
                sha256: "cd".repeat(32),
            }],
            ..Default::default()
        };
        ManagedHostState::HostReprovision {
            retry_count: 0,
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: task.upgrade_task_id.clone(),
                firmware_type: component,
                final_version: task.target_version.clone(),
                started_at,
                deadline: started_at + chrono::Duration::hours(1),
                delivered_at: None,
                power_drains_needed: None,
                task_json: serde_json::to_string(&task).unwrap(),
                result: None,
            },
        }
    };
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(&mut txn, &id, &waiting(FirmwareComponentType::Bmc))
        .await
        .unwrap();
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    // A non-NIC task needs no NIC information and cannot invalidate either approval.
    assert!(matches!(
        action(&env, id).await,
        fac::Action::FirmwareUpgrade(_)
    ));
    assert_eq!(
        machine(&env, id).await.status.nic_firmware_baseline,
        Some(baseline.clone())
    );
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(&mut txn, &id, &waiting(FirmwareComponentType::Cx7))
        .await
        .unwrap();
    txn.commit().await.unwrap();
    inventory(&env, id, vec![bluefield.clone()]).await;
    let before = machine(&env, id).await;
    let poll_as = |scout| {
        env.api.forge_agent_control(authenticated(
            ForgeAgentControlRequest {
                machine_id: Some(id.into()),
                ..Default::default()
            },
            scout,
        ))
    };
    let poll = || poll_as(id.into());
    // A shared legacy client cannot checkpoint delivery once the host has approved cards.
    let shared = Request::new(ForgeAgentControlRequest {
        machine_id: Some(id.into()),
        ..Default::default()
    });
    assert_eq!(
        env.api
            .forge_agent_control(shared)
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    // An authenticated Scout polling another host must not receive its CX7 task
    // or checkpoint delivery, even if the inventory is incomplete.
    let other_host = MachineId::new(MachineIdSource::Tpm, [3; 32], MachineType::Host);
    assert_eq!(
        poll_as(other_host).await.unwrap_err().code(),
        Code::PermissionDenied
    );
    // An incomplete inventory cannot commit delivery or the contact used to
    // infer delivery. A fresh complete Scout report permits the same task.
    assert_eq!(poll().await.unwrap_err().code(), Code::FailedPrecondition);
    let rejected = machine(&env, id).await;
    assert_eq!(rejected.state.version, before.state.version);
    assert_eq!(rejected.state.value, before.state.value);
    assert_eq!(
        rejected.status.last_scout_contact_time,
        before.status.last_scout_contact_time
    );
    assert_eq!(
        rejected.status.nic_firmware_baseline,
        Some(baseline.clone())
    );
    // A matching MAC with an omitted GUID requests another report; a different
    // physical GUID cannot be used to deliver the task.
    let mut missing_guid = cx7.clone();
    missing_guid.base_guid = None;
    inventory(&env, id, vec![bluefield.clone(), missing_guid.clone()]).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    // Scout may find that the last card disappeared after Core asked for a new inventory.
    inventory(&env, id, Vec::new()).await;
    let missing_card = poll().await.unwrap_err();
    assert_eq!(missing_card.code(), Code::FailedPrecondition);
    assert!(
        missing_card
            .message()
            .contains("cannot identify approved NIC")
    );
    assert_eq!(machine(&env, id).await.state.value, before.state.value);
    missing_guid.base_guid = Some("different-card".into());
    inventory(&env, id, vec![bluefield.clone(), missing_guid]).await;
    assert_eq!(poll().await.unwrap_err().code(), Code::FailedPrecondition);
    // An identified card can temporarily lack a PSID. Request a fresh report
    // without committing delivery; a conflicting known part number still rejects.
    let mut partial = cx7.clone();
    partial.psid.clear();
    inventory(&env, id, vec![bluefield.clone(), partial.clone()]).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let refreshing = machine(&env, id).await;
    assert_eq!(refreshing.state.version, before.state.version);
    assert_eq!(refreshing.state.value, before.state.value);
    // An unknown PSID on the selected card also leaves an unlocated sibling ambiguous.
    let mut unlocated = cx7.clone();
    unlocated.pci_name = "/dev/mst/unknown".into();
    unlocated.base_mac = "02:00:00:00:cd:ef".into();
    unlocated.base_guid = Some("another-function".into());
    inventory(
        &env,
        id,
        vec![bluefield.clone(), partial.clone(), unlocated],
    )
    .await;
    let overlap = poll().await.unwrap_err();
    assert_eq!(overlap.code(), Code::FailedPrecondition);
    assert!(
        overlap
            .message()
            .contains("cannot exclude an overlapping NIC")
    );
    partial.part_number = "another-part".into();
    inventory(&env, id, vec![bluefield.clone(), partial]).await;
    assert_eq!(poll().await.unwrap_err().code(), Code::FailedPrecondition);
    let owner = HardwareDispatchOwner::MlxAdmin {
        machine_id: id.into(),
        command: MlxAdminCommand::ConfigSet,
    };
    // Each event supersedes a complete inventory. Scout must refresh before
    // receiving the task or extending its delivery deadline.
    for (event, rebooted) in [("hardware command settled", false), ("host rebooted", true)] {
        inventory(&env, id, vec![bluefield.clone(), cx7.clone()]).await;
        let mut txn = env.pool.txn_begin().await.unwrap();
        if rebooted {
            db::machine::update_reboot_time(&before, &mut txn)
                .await
                .unwrap();
        } else {
            let token = uuid::Uuid::new_v4();
            db::hardware_dispatch::begin(&mut txn, token, &owner)
                .await
                .unwrap();
            assert!(
                db::hardware_dispatch::settle(&mut txn, id, token, &owner)
                    .await
                    .unwrap()
            );
        }
        txn.commit().await.unwrap();
        assert!(
            matches!(action(&env, id).await, fac::Action::MlxDeviceInfoReport(_)),
            "{event}"
        );
        let refreshing = machine(&env, id).await;
        assert_eq!(refreshing.state.value, before.state.value);
        assert_eq!(refreshing.state.version, before.state.version);
        assert_eq!(
            refreshing.status.last_scout_contact_time,
            before.status.last_scout_contact_time
        );
        assert_eq!(
            refreshing.status.nic_firmware_baseline,
            Some(baseline.clone())
        );
    }
    // MFT identifies the BlueField even when it omits its part number and PSID.
    // The packaged upgrade script only considers the CX7.
    let bluefield = pb::MlxDeviceInfo {
        part_number: String::new(),
        psid: String::new(),
        ..bluefield
    };
    // A MAC-only approval must likewise request inventory while its MAC is
    // absent, then deliver the same task when the full identity returns.
    let mut baseline = baseline;
    baseline.cards[0].base_guid = None;
    let mut txn = env.db_txn().await;
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let mut missing_mac = cx7.clone();
    missing_mac.base_mac.clear();
    inventory(&env, id, vec![bluefield.clone(), missing_mac]).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let held = machine(&env, id).await;
    assert_eq!(held.state.value, before.state.value);
    assert_eq!(held.status.nic_firmware_baseline, Some(baseline.clone()));
    inventory(&env, id, vec![bluefield, cx7]).await;
    for _ in 0..2 {
        let fac::Action::FirmwareUpgrade(upgrade) = action(&env, id).await else {
            panic!("expected CX7 task")
        };
        assert_eq!(upgrade.task.unwrap().upgrade_task_id, "legacy-CX7");
        let current = machine(&env, id).await;
        assert!(matches!(
            current.state.value,
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                    delivered_at: Some(_),
                    ..
                },
                ..
            }
        ));
        let saved = current.status.nic_firmware_baseline.unwrap();
        assert_eq!(saved.cards, baseline.cards);
        assert_eq!(
            saved.restoration_targets.as_slice(),
            std::slice::from_ref(&baseline.cards[0].selector)
        );
        assert!(saved.qualification_required && !saved.preparation_checked);
    }
    // Even if every approved card already needs restoration, another command
    // may own the hardware by the time Scout asks for the delivered task again.
    let mut dirty = machine(&env, id)
        .await
        .status
        .nic_firmware_baseline
        .unwrap();
    assert!(dirty.invalidate(baseline.cards[1].selector.clone()));
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &dirty)
        .await
        .unwrap();
    let pending = uuid::Uuid::new_v4();
    db::hardware_dispatch::begin(&mut txn, pending, &owner)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before_replay = machine(&env, id).await;
    assert_eq!(poll().await.unwrap_err().code(), Code::FailedPrecondition);
    let blocked = machine(&env, id).await;
    assert_eq!(
        blocked.status.last_scout_contact_time,
        before_replay.status.last_scout_contact_time
    );
    assert_eq!(blocked.status.nic_firmware_baseline, Some(dirty));
    assert_eq!(
        blocked.status.hardware_dispatch,
        before_replay.status.hardware_dispatch
    );

    // A poll which already read the delivered task must not release it after a
    // different lifecycle takes the host. Hold the same machine row as production.
    let mut replacing = env.pool.txn_begin().await.unwrap();
    let current = machine(&env, id).await;
    assert!(matches!(
        db::machine::lock_controller_state(&mut replacing, &id, current.current_version())
            .await
            .unwrap(),
        db::ConditionalWrite::Applied(())
    ));
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(replacing.as_pgconn())
        .await
        .unwrap();
    let replay = poll();
    tokio::pin!(replay);
    tokio::select! {
        result=&mut replay=>panic!("replay completed before row release: {result:?}"),
        _=wait_for_blocked_query(&env.pool,pid,"UPDATE machines SET last_scout_contact_time")=>{}
    }
    db::machine::update_state(&mut replacing, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    replacing.commit().await.unwrap();
    assert_eq!(replay.await.unwrap_err().code(), Code::Aborted);
}

/// Scout can reset IB link registers before a storage cleanup fails. Keep the
/// configuration obligation on redelivery while preserving firmware-only approvals.
#[crate::sqlx_test]
async fn host_cleanup_preserves_firmware_only_approval(pool: sqlx::PgPool) {
    let env = environment(pool).await;
    let id = *create_managed_host(&env).await.id;
    let target = fixtures::target();
    let now = Utc::now();
    let mut configured = NicFirmwareBaselineCard {
        selector: target.selector,
        base_guid: None,
        resolution: target.resolution,
        received_at: now,
        observed_at: now,
    };
    configured.resolution.entry.device_config = Some(configured.resolution.entry.image.clone());
    let mut firmware_only = configured.clone();
    firmware_only.selector = NicFirmwareCardSelector::Guid("firmware-only".into());
    firmware_only.resolution.entry.device_config = None;
    let baseline = NicFirmwareBaseline {
        cards: vec![configured.clone(), firmware_only],
        preparation_checked: true,
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::nic_firmware::preparation::store_baseline(&mut txn, id, &baseline)
        .await
        .unwrap();
    // An on-demand SKU inventory cannot erase previously applied parameters.
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::BomValidating {
            bom_validating_state: model::machine::BomValidating::UpdatingInventory(
                Default::default(),
            ),
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert!(matches!(
        action(&env, id).await,
        fac::Action::Rediscovery(_)
    ));
    assert_eq!(
        machine(&env, id)
            .await
            .status
            .nic_firmware_baseline
            .as_ref(),
        Some(&baseline)
    );
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::WaitingForCleanup {
            cleanup_state: model::machine::CleanupState::HostCleanup {
                boss_controller_id: None,
            },
            cleanup_context: model::machine::CleanupContext::Deprovision,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // Both the first grant and a retry after a lost response retain exactly one duty.
    for _ in 0..2 {
        assert!(matches!(action(&env, id).await, fac::Action::Reset(_)));
        let saved = machine(&env, id)
            .await
            .status
            .nic_firmware_baseline
            .unwrap();
        assert_eq!(saved.cards, baseline.cards);
        assert_eq!(
            saved.restoration_targets.as_slice(),
            std::slice::from_ref(&configured.selector)
        );
        assert!(saved.qualification_required && !saved.preparation_checked);
    }
    // A clean initial-discovery marker cannot bypass an outstanding restoration.
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let host = machine(&env, id).await;
    assert!(matches!(
        host.state.value,
        ManagedHostState::CheckingNicFirmware { .. }
    ));
    assert_eq!(
        host.status
            .nic_firmware_baseline
            .unwrap()
            .restoration_targets,
        vec![configured.selector]
    );
}
