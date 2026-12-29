// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Recheck the site's firmware ownership and the complete NIC inventory at tenant handoff.

use libmlx::firmware::config::{FirmwareFlasherProfile, FlashSpec};

use super::*;

/// Resume a completed tenant flash at its first post-activation inventory request.
async fn activated_allocation(
    env: &TestEnv,
    host: &TestManagedHost,
) -> (NicFirmwareTarget, NicFirmwareBaseline) {
    let segment = env.create_vpc_and_tenant_segment().await;
    let (tenant, provider) = select_tenant_image(env).await;
    let request = tenant_firmware_allocation_request(host, segment, FIXTURE_TENANT_ORG_ID);
    let owner = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();

    let mut admitted = fixtures::operation();
    admitted.options = env.config.firmware_global.nic_firmware_platforms[0]
        .options
        .clone();
    admitted.purpose = NicFirmwarePurpose::Allocation {
        instance_id: owner,
        current_cards: Some(vec![]),
    };
    admitted.phase = NicFirmwarePhase::Reobserving {
        not_before: Utc::now(),
    };
    let card = fixtures::target();
    let identity = NicFirmwareCardSelector::Guid(device(&card).base_guid.unwrap());
    admitted.targets[0].selector = identity.clone();
    admitted.targets[0].resolution.scope = NicFirmwareSelectionScope::Allocation;
    admitted.targets[0].resolution.profile_version = tenant.version;
    admitted.targets[0].receipt = Some(complete(&admitted, &admitted.targets[0]));
    let previous = device(&provider).try_into().unwrap();
    let now = Utc::now();
    let mut txn = env.db_txn().await;
    let release = db::nic_firmware::baseline::update(&mut txn, *host.id, |baseline| {
        baseline.cards.push(VerifiedNicFirmware::from_inventory(
            &provider,
            identity.clone(),
            &previous,
            now,
            now,
        ));
        baseline.record_submission(
            &admitted.operation_id,
            &identity,
            &card.resolution.entry.firmware,
            &[previous],
        );
        baseline.clone()
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert!(
        release
            .writes
            .iter()
            .any(|write| write.identity == identity)
    );
    seed(env, *host.id, admitted).await;
    (card, release)
}

#[crate::sqlx_test]
async fn tenant_handoff_holds_legacy_conflict_and_rejects_an_unadmitted_write(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.ewethers_config = get_config().ewethers_config;
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config.clone())).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let (card, release) = Box::pin(activated_allocation(&env, &host)).await;
    let mut devices = inventory_with_attached_dpu(&env, id, device(&card)).await;
    spx_firmware_inventory(&env, id, &devices).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(&env, id, &card, status(&card, false)).await;
    let restored = operation(&env, id).await;
    assert!(matches!(
        restored.phase,
        NicFirmwarePhase::RestoringLockdown {
            target_index: 0,
            failure: None
        }
    ));
    assert_eq!(
        restored.lockdown.result,
        Some(NicFirmwareLockdownResult::Status(
            NicFirmwareLockdownStatus::Unlocked
        ))
    );
    let verified = saved_baseline(&env, id).await;
    assert!(
        matches!(&verified.restoring, Some(proof) if proof.operation_id == restored.operation_id && proof.cards.len() == 1)
    );

    // The legacy writer claims this exact hardware after Scout's final readback.
    let entry = &card.resolution.entry;
    let firmware = &entry.firmware;
    let mut conflicting = config.clone();
    conflicting
        .supernic_firmware_profiles
        .entry(firmware.part_number.clone())
        .or_default()
        .insert(
            firmware.psid.clone(),
            FirmwareFlasherProfile {
                firmware_spec: firmware.clone(),
                flash_spec: FlashSpec {
                    firmware_url: entry.image.url.to_string(),
                    firmware_credentials: None,
                    device_conf_url: None,
                    device_conf_credentials: None,
                    verify_from_cache: false,
                    cache_dir: None,
                },
                flash_options: Default::default(),
            },
        );
    let conflict = env.restart_with_config(conflicting).await;
    conflict
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let held = machine(&conflict, id).await;
    assert!(matches!(held.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("legacy SuperNIC")
            && reason.contains(&firmware.part_number) && reason.contains(&firmware.psid)));
    assert_eq!(
        held.state.value,
        ManagedHostState::NicFirmwareUpdating {
            operation: restored.clone()
        }
    );
    assert_eq!(saved_baseline(&conflict, id).await, verified);

    // After the profile is corrected, Scout reports a newly present NIC that also
    // selects the tenant image. The original receipt authorizes only the first card.
    let corrected = conflict.restart_with_config(config).await;
    let mut extra = card;
    extra.pci_name = "0000:02:00.0".into();
    extra.selector = NicFirmwareCardSelector::Mac("02:00:00:00:00:02".parse().unwrap());
    extra.resolution.entry.firmware.version = "1.0.0".into();
    devices.push(device(&extra));
    inventory(&corrected, id, devices).await;
    corrected
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    let stopped = operation(&corrected, id).await;
    assert!(matches!(stopped.phase, NicFirmwarePhase::Failed { reason }
        if reason.contains(&extra.pci_name) && reason.contains("outside the admitted operation")));
    assert_eq!(stopped.targets, restored.targets);
    assert_eq!(saved_baseline(&corrected, id).await, release);
}
