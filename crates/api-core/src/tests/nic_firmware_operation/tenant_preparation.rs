// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Exercise a tenant's frozen firmware profile through ordinary host allocation.

use carbide_uuid::instance::InstanceId;
use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
use model::nic_firmware::{
    NicFirmwareProfile, NicFirmwareProfileConfig, NicFirmwareSelectionScope,
};

use super::idle_preflight::{create_ready_host, idle_environment};
use super::idle_preparation::manager;
use super::initial_preparation::inventory_with_attached_dpu;
use super::*;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::instance_allocate::{
    create_spx_allocation_request, set_tenant_nic_firmware_profile,
    tenant_firmware_allocation_request,
};

mod handoff;
mod recovery;

/// Select the tenant image and return the provider's newer catalog image.
///
/// # Arguments
/// * `env` - Site serving the fixture tenant and firmware catalog.
async fn select_tenant_image(env: &TestEnv) -> (NicFirmwareProfile, NicFirmwareTarget) {
    let resolution = fixtures::target().resolution;
    let mut txn = env.db_txn().await;
    let selected = db::nic_firmware::create(
        &mut txn,
        &resolution.profile_id,
        &NicFirmwareProfileConfig {
            entries: vec![resolution.entry],
        },
    )
    .await
    .unwrap();
    let mut provider = fixtures::target();
    let resolution = &mut provider.resolution;
    resolution.profile_id = "provider".parse().unwrap();
    resolution.entry.firmware.version = "2.0.0".into();
    resolution.entry.image.sha256 = "cd".repeat(32);
    resolution.entry.image.url = "https://firmware.example.test/provider.bin"
        .parse()
        .unwrap();
    let profile = db::nic_firmware::create(
        &mut txn,
        &resolution.profile_id,
        &NicFirmwareProfileConfig {
            entries: vec![resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    resolution.profile_version = profile.version;
    txn.commit().await.unwrap();
    set_tenant_nic_firmware_profile(env, Some(&selected.id.to_string())).await;
    (selected, provider)
}

/// Submit the public allocation and wait for its first read-only firmware check.
///
/// # Arguments
/// * `env` - Generic updater site with the fixture tenant's profile selected.
/// * `host` - Ready managed host named by the request.
/// * `request` - Plain or SPX configuration to capture for this allocation.
async fn allocate_for_preparation(
    env: &TestEnv,
    host: &TestManagedHost,
    request: rpc::forge::InstanceAllocationRequest,
) -> InstanceId {
    let attachments = request
        .config
        .as_ref()
        .unwrap()
        .spxconfig
        .as_ref()
        .map_or(0, |config| config.spx_attachments.len());
    let instance_id = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let owner = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    let frozen = owner.nic_firmware_snapshot.unwrap();
    assert!(frozen.check_before_handoff);
    assert_eq!(frozen.targets.len(), attachments);
    // A tenant can request a reset as soon as allocation commits, before the
    // controller picks up the firmware check.
    assert_eq!(
        machine(env, *host.id).await.state.value,
        ManagedHostState::Ready
    );
    assert_tenant_power_blocked(env, instance_id).await;
    env.run_machine_state_controller_iteration_until_state_condition(&host.id, 5, |m| {
        matches!(m.current_state(), ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware { instance_id: id, .. },
        } if *id == instance_id)
    })
    .await;
    assert!(
        host.snapshot(&mut env.db_reader())
            .await
            .use_admin_network()
    );
    assert_eq!(
        env.one_instance(instance_id).await.status().tenant(),
        rpc::forge::TenantState::Provisioning
    );
    assert!(matches!(
        (env.config.is_svpc_enabled(), action(env, *host.id).await),
        (false, fac::Action::MlxDeviceInfoReport(_))
            | (true, fac::Action::IdleMlxDeviceInfoReport(_))
    ));
    instance_id
}

/// Verify that a denied tenant reset preserves the BMC power state and one-time boot choice.
///
/// # Arguments
/// * `env` - Site serving the tenant power RPC and recording BMC actions.
/// * `instance_id` - Allocation still awaiting NIC firmware preparation.
async fn assert_tenant_power_blocked(env: &TestEnv, instance_id: InstanceId) {
    let power = env.redfish_sim.timepoint();
    let error = env
        .api
        .invoke_instance_power(Request::new(rpc::forge::InstancePowerRequest {
            instance_id: Some(instance_id),
            operation: rpc::forge::instance_power_request::Operation::PowerReset.into(),
            boot_with_custom_ipxe: true,
            apply_updates_on_reboot: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware preparation"));
    assert!(env.redfish_sim.actions_since(&power).all_hosts().is_empty());
    assert!(
        !db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .unwrap()
            .custom_pxe_reboot_requested
    );
}

/// Two ordinary allocations freeze the same image. Only the host running newer
/// firmware needs the updater's one slot; the exact image can proceed immediately.
#[crate::sqlx_test]
async fn plain_allocations_apply_the_frozen_tenant_image_before_handoff(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let newer = create_ready_host(&env).await;
    let current = create_ready_host(&env).await;
    let card = fixtures::target();
    // Only the tenant selects an image. A historical approval still belongs to
    // the provider even when its image is no longer selected at the site.
    let (selected, installed) = select_tenant_image(&env).await;
    let request = |host| tenant_firmware_allocation_request(host, segment, FIXTURE_TENANT_ORG_ID);
    let needs_update = allocate_for_preparation(&env, &newer, request(&newer)).await;
    allocate_for_preparation(&env, &current, request(&current)).await;

    // The operator replaces the selected image after both allocations. Its new
    // version already runs on the first host, so a live catalog read would skip it.
    let mut replacement = selected.config.clone();
    replacement.entries[0] = installed.resolution.entry.clone();
    let mut txn = env.db_txn().await;
    db::nic_firmware::update(&mut txn, &selected.id, &replacement, selected.version)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let previous = device(&installed);
    let now = Utc::now();
    let provider = VerifiedNicFirmware::from_inventory(
        &installed,
        NicFirmwareCardSelector::Guid(previous.base_guid.clone().unwrap()),
        &previous.try_into().unwrap(),
        now,
        now,
    );
    // Admission and handoff must preserve the provider image for release.
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, *newer.id, |baseline| {
        baseline.cards.push(provider.clone())
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // This second NIC needs no flash. The manager must still retain its identity
    // so its disappearance can block the allocation's final handoff.
    let mut peer = card.clone();
    peer.pci_name = "0000:02:00.0".into();
    peer.selector = NicFirmwareCardSelector::Mac("02:00:00:00:00:03".parse().unwrap());
    let mut report = inventory_with_attached_dpu(&env, *newer.id, device(&installed)).await;
    report.push(device(&peer));
    inventory(&env, *newer.id, report).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let read = lockdown_action(&env, *newer.id).await;
    assert!(matches!(read.request, Some(LockdownRequest::Status(_))));
    let reply = lockdown_observation(&read, &installed, status(&installed, false));
    // A release writer can hold Instance while Scout's physical read completes.
    // Defer the reply without advancing its revision, then accept that same reply.
    let mut owner_writer = env.db_txn().await;
    db::instance::find_live_by_machine_id_for_update(owner_writer.as_mut(), &newer.id)
        .await
        .unwrap()
        .expect("the allocation owns this host");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        publish(&env, *newer.id, reply.clone()),
    )
    .await
    .expect("Scout must yield a busy allocation row");
    let deferred = machine(&env, *newer.id).await;
    assert_eq!(
        deferred.current_version().to_string(),
        read.controller_state_version
    );
    assert!(
        matches!(deferred.current_state(), ManagedHostState::Assigned {
        instance_state: InstanceState::CheckingNicFirmware { preparation, .. },
    } if matches!(preparation.targets.as_slice(), [target] if target.lockdown.is_none()))
    );
    owner_writer.rollback().await.unwrap();
    publish(&env, *newer.id, reply).await;
    manager(&env).run_single_iteration().await.unwrap();
    let admitted = operation(&env, *newer.id).await;
    let NicFirmwarePurpose::Allocation {
        instance_id,
        current_cards,
    } = &admitted.purpose
    else {
        panic!("the active operation belongs to the allocation")
    };
    assert_eq!(*instance_id, needs_update);
    let Some([unchanged]) = current_cards.as_deref() else {
        panic!("one unflashed peer is due at handoff")
    };
    assert_eq!(
        unchanged.identity,
        NicFirmwareCardSelector::Guid(device(&peer).base_guid.unwrap())
    );
    let [target] = admitted.targets.as_slice() else {
        panic!("one host NIC needs a downgrade")
    };
    assert_eq!(target.pci_name, installed.pci_name);
    assert_eq!(
        target.resolution.scope,
        NicFirmwareSelectionScope::Allocation
    );
    assert_eq!(target.resolution.profile_id, selected.id);
    assert_eq!(target.resolution.profile_version, selected.version);
    assert_eq!(target.resolution.entry, selected.config.entries[0]);

    // The second host has an independent physical card on its original image.
    let mut second_host_card = card;
    second_host_card.selector = NicFirmwareCardSelector::Mac("02:00:00:00:00:02".parse().unwrap());
    let report = inventory_with_attached_dpu(&env, *current.id, device(&second_host_card)).await;
    inventory(&env, *current.id, report).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&env, *current.id).await.state.value,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForDpaToBeReady
        },
    );
    assert_eq!(
        operation(&env, *newer.id).await.operation_id,
        admitted.operation_id
    );

    Box::pin(verify_tenant_handoff(
        &env, *newer.id, admitted, &installed, &peer, provider,
    ))
    .await;
}

/// Exercise physical reselection before Scout receives a write and before the
/// allocation can finish after independent lockdown readback.
///
/// # Arguments
/// * `env`, `host` - The site and host of the manager-admitted downgrade.
/// * `admitted` - The exact saved allocation operation and its card identities.
/// * `installed` - The provider image that release must still restore.
/// * `peer` - The other NIC already on the tenant's image at admission.
/// * `provider` - Original approval saved before the manager admitted the tenant write.
async fn verify_tenant_handoff(
    env: &TestEnv,
    host: HostMachineId,
    admitted: NicFirmwareOperation,
    installed: &NicFirmwareTarget,
    peer: &NicFirmwareTarget,
    provider: VerifiedNicFirmware,
) {
    let target = &admitted.targets[0];
    let mut flashed = installed.clone();
    flashed.resolution = target.resolution.clone();
    publish(env, host, missing(&admitted, target, "allocation-helper")).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    report_lockdown(env, host, installed, status(installed, false)).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    // The target disappears between the unlock check and its first submission.
    let mut available = inventory_with_attached_dpu(env, host, device(peer)).await;
    inventory(env, host, available.clone()).await;
    assert!(
        matches!(command(action(env, host).await), fac::mlx_device_action::Command::ObserveFirmwareUpdate(observe)
        if observe.operation_id == admitted.operation_id)
    );
    assert!(saved_baseline(env, host).await.writes.is_empty());
    available.push(device(installed));
    inventory(env, host, available).await;
    assert!(
        matches!(command(action(env, host).await), fac::mlx_device_action::Command::UpdateFirmware(update)
        if update.operation_id == admitted.operation_id)
    );
    publish(
        env,
        host,
        observation(
            &admitted,
            target,
            FirmwareResult::Receipt(complete(&admitted, target).into()),
        ),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let release = saved_baseline(env, host).await;
    assert_eq!(release.cards, vec![provider]);
    assert!(
        release
            .writes
            .iter()
            .any(|write| write.identity == target.selector)
    );

    let without_peer = inventory_with_attached_dpu(env, host, device(&flashed)).await;
    let mut full = without_peer.clone();
    full.push(device(peer));
    let collect_and_read_lockdown = || async {
        inventory(env, host, full.clone()).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(env, host, &flashed, status(&flashed, false)).await;
    };
    collect_and_read_lockdown().await;
    // A newer whole-host report arrives after the independent lockdown readback.
    inventory(env, host, without_peer.clone()).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        operation(env, host).await.phase,
        NicFirmwarePhase::Reobserving { .. }
    ));
    // A second collection still lacks the admitted peer. Keep asking for physical
    // inventory and tell the operator which NIC is missing without repeating lockdown.
    inventory(env, host, without_peer).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let waiting = machine(env, host).await;
    assert!(matches!(waiting.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
        if reason.contains(&device(peer).base_guid.unwrap())));
    assert!(matches!(
        action(env, host).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    collect_and_read_lockdown().await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(env, host).await.state.value,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForDpaToBeReady,
        }
    );
    assert_eq!(saved_baseline(env, host).await, release);
}

/// A firmware-only report authenticates the host but omits its embedded machine
/// ID, as Scout does when it receives an IdleMlxDeviceInfoReport action.
///
/// # Arguments
/// * `env`, `id` - Core and the authenticated physical Scout.
/// * `devices` - Complete observation including the host's attached DPU.
async fn spx_firmware_inventory(env: &TestEnv, id: HostMachineId, devices: &[pb::MlxDeviceInfo]) {
    env.api
        .publish_mlx_device_report(authenticated(
            pb::PublishMlxDeviceReportRequest {
                report: Some(pb::MlxDeviceReport {
                    machine_id: None,
                    timestamp: Some(Utc::now().into()),
                    devices: devices.to_vec(),
                    ..Default::default()
                }),
                is_partial: false,
            },
            id.into(),
        ))
        .await
        .unwrap();
}

/// Complete the requested independent status read from a SiteCache-capable Scout.
///
/// # Arguments
/// * `env`, `id` - Core and the authenticated physical Scout.
/// * `card` - The unlocked NIC supplying the observed identity and firmware version.
async fn site_cache_status(env: &TestEnv, id: HostMachineId, card: &NicFirmwareTarget) {
    let fac::mlx_device_action::Command::Lockdown(read) =
        command(action_with_site_cache_support(env, id, true).await)
    else {
        panic!("expected a read of the allocated NIC's lockdown state")
    };
    assert!(matches!(read.request, Some(LockdownRequest::Status(_))));
    publish(
        env,
        id,
        lockdown_observation(&read, card, status(card, false)),
    )
    .await;
}

/// A bound SPX card uses the generic updater before ordinary DPA provisioning.
/// Its firmware inventory must not register additional interfaces for allocation.
#[crate::sqlx_test]
async fn spx_allocation_checks_generic_image_before_dpa_provisioning(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.ewethers_config = get_config().ewethers_config;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    assert!(config.is_svpc_enabled());
    assert!(config.legacy_supernic_firmware_pairs().is_empty());
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let (tenant, mut installed) = select_tenant_image(&env).await;
    // A site default may coexist with the tenant allocation's different image.
    let mut txn = env.db_txn().await;
    let resolution = &installed.resolution;
    db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: resolution.entry.firmware.part_number.clone(),
            psid: resolution.entry.firmware.psid.clone(),
        },
        &resolution.profile_id,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let request = create_spx_allocation_request(&env, &host, segment).await;
    let owner = allocate_for_preparation(&env, &host, request).await;
    let interfaces = || db::dpa_interface::find_by_machine_id(&env.pool, id, Default::default());
    let before = interfaces().await.unwrap();
    let [bound] = before.as_slice() else {
        panic!("one SPX attachment is bound")
    };
    assert!(bound.use_admin_network());
    installed.pci_name = bound.pci_name.clone();
    installed.selector = NicFirmwareCardSelector::Mac(bound.mac_address);
    let mut report = inventory_with_attached_dpu(&env, id, device(&installed)).await;
    // This NIC is eligible for ordinary SuperNIC registration. Its hardware pair
    // has no tenant selection, so it must not be flashed alongside the bound card.
    let extra = pb::MlxDeviceInfo {
        pci_name: "0000:dd:00.0".into(),
        base_mac: "02:11:22:33:44:77".into(),
        device_type: "ConnectX8".into(),
        device_description: "ConnectX-8 SuperNIC".into(),
        part_number: "unselected-part".into(),
        psid: "unselected-psid".into(),
        ..Default::default()
    };
    report.push(extra.clone());
    spx_firmware_inventory(&env, id, &report).await;
    let saved = stored_inventory(&env.pool, id).await.unwrap();
    assert!(saved.devices.contains(&extra.clone().try_into().unwrap()));
    let after = interfaces().await.unwrap();
    assert!(matches!(after.as_slice(), [card] if card.id == bound.id));

    // The first physical poll advertised no SiteCache support. The manager must
    // leave the allocation pending until the upgraded Scout identifies itself.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let manager = manager(&env);
    manager.run_single_iteration().await.unwrap();
    let ManagedHostState::Assigned {
        instance_state: InstanceState::CheckingNicFirmware { preparation, .. },
    } = machine(&env, id).await.state.value
    else {
        panic!("an unsupported Scout cannot reserve a tenant update");
    };
    assert!(
        preparation
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("does not support NIC firmware SiteCache")
    );
    action_with_site_cache_support(&env, id, true).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    site_cache_status(&env, id, &installed).await;
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::SiteCache);
    assert!(
        matches!(admitted.purpose, NicFirmwarePurpose::Allocation { instance_id, .. } if instance_id == owner)
    );
    let [target] = admitted.targets.as_slice() else {
        panic!("only the bound physical NIC needs firmware")
    };
    assert_eq!(target.pci_name, bound.pci_name);
    assert_eq!(
        target.selector,
        NicFirmwareCardSelector::Guid(device(&installed).base_guid.unwrap())
    );
    assert_eq!(target.resolution.entry, tenant.config.entries[0]);

    publish(&env, id, missing(&admitted, target, "spx-scout")).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    site_cache_status(&env, id, &installed).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(
        matches!(command(action_with_site_cache_support(&env, id, true).await),
        fac::mlx_device_action::Command::UpdateFirmware(update) if update.operation_id == admitted.operation_id)
    );
    publish(
        &env,
        id,
        observation(
            &admitted,
            target,
            FirmwareResult::Receipt(complete(&admitted, target).into()),
        ),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::IdleMlxDeviceInfoReport(_)
    ));
    let mut flashed = installed;
    flashed.resolution = target.resolution.clone();
    report[0] = device(&flashed);
    spx_firmware_inventory(&env, id, &report).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    site_cache_status(&env, id, &flashed).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert_eq!(
        machine(&env, id).await.state.value,
        ManagedHostState::Assigned {
            instance_state: InstanceState::DpaProvisioning,
        }
    );

    // A normal startup report of the same inventory registers the extra card.
    assert!(matches!(interfaces().await.unwrap().as_slice(), [card] if card.id == bound.id));
    inventory(&env, id, report).await;
    let after = interfaces().await.unwrap();
    assert!(
        after.iter().any(|card| card.pci_name == extra.pci_name
            && card.mac_address.to_string() == extra.base_mac)
    );
}
