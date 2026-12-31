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
use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use carbide_host_support::bootstrap_ca::BootstrapCaSource;
use carbide_uuid::machine::{MachineId, MachineInterfaceId};
use chrono::Utc;
use common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_test_env, create_test_env_with_overrides, get_config,
};
use config_version::ConfigVersion;
use db::{
    TransactionVending as _, {self},
};
use futures_util::FutureExt;
use mac_address::MacAddress;
use model::firmware::FirmwareComponentType;
use model::machine::{
    CleanupContext, DpuInitState, HostReprovisionState, InstanceState, MachineState,
    ManagedHostState, ReadyBootConfigState, SetBootOrderInfo, SetBootOrderState,
};
use model::machine_boot_interface::MachineBootInterfaceTarget;
use model::test_support::ManagedHostConfig;
use rpc::forge::CloudInitInstructionsRequest;
use rpc::forge::forge_server::Forge;

use crate::test_support::builder::TestApiBuilder;
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::test_support::mac_address_pool::DPU_OOB_MAC_ADDRESS_POOL;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common;
use crate::tests::common::api_fixtures::site_explorer::MockExploredHost;
use crate::tests::common::postgres::pending_at;
use crate::tests::common::rpc_builder::DhcpDiscovery;
use crate::tests::instance_allocate::{
    set_tenant_nic_firmware_profile, tenant_firmware_allocation_request,
};
use crate::tests::instance_ipxe_behaviors::create_instance;
use crate::tests::nic_firmware_operation::{create_ready_host_for_nic_firmware, idle_config};

async fn move_machine_to_needed_state(
    machine_id: MachineId,
    state: &ManagedHostState,
    pool: &sqlx::PgPool,
) {
    let mut txn = pool
        .txn_begin()
        .await
        .expect("Unable to create transaction on database pool");
    let machine = db::machine::find_one(
        txn.as_mut(),
        &machine_id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();

    db::machine::advance(&machine, &mut txn, state, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

async fn get_pxe_instructions(
    env: &TestEnv,
    interface_id: MachineInterfaceId,
    arch: rpc::forge::MachineArchitecture,
    product: Option<String>,
) -> rpc::forge::PxeInstructions {
    let iface = db::machine_interface::find_one(&env.pool, interface_id)
        .await
        .unwrap();
    let client_ip = iface
        .addresses
        .first()
        .expect("interface must have at least one address to PXE boot")
        .to_string();

    env.api
        .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
            arch: arch as i32,
            product,
            client_ip: Some(client_ip),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
}

#[crate::sqlx_test]
async fn test_pxe_dpu_ready(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (_host_id, dpu_id) = common::api_fixtures::create_managed_host(&env).await.into();
    move_machine_to_needed_state(dpu_id.into(), &ManagedHostState::Ready, &env.pool).await;

    let dpu_interface_id = db::machine_interface::find_by_machine_ids(&env.pool, &[dpu_id])
        .await
        .unwrap()[&dpu_id][0]
        .id;

    let instructions = get_pxe_instructions(
        &env,
        dpu_interface_id,
        rpc::forge::MachineArchitecture::Arm,
        Some("Fake Bluefield".to_string()),
    )
    .await;
    assert!(
        instructions.pxe_script.contains("Current state: Ready"),
        "Actual script: {}",
        instructions.pxe_script
    );
    assert!(instructions.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));
}

#[crate::sqlx_test]
async fn test_pxe_dpu_waiting_for_network_install(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let mh = common::api_fixtures::dpu::create_dpu_machine_in_waiting_for_network_install(
        &env,
        &host_config,
    )
    .await;

    let machine = mh.dpu().db_machine(&env.pool).await;

    assert_eq!(
        machine.current_state(),
        &ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(mh.dpu_ids[0], DpuInitState::WaitingForNetworkConfig)]),
            },
        }
    );

    let instructions = get_pxe_instructions(
        &env,
        machine.status.interfaces.first().unwrap().id,
        rpc::forge::MachineArchitecture::Arm,
        Some("Fake Bluefield".to_string()),
    )
    .await;

    assert!(
        instructions
            .pxe_script
            .contains("Current state: DPUInitializing/WaitingForNetworkConfig"),
        "Actual script: {}",
        instructions.pxe_script
    );
    assert!(instructions.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    assert!(!instructions.pxe_script.contains("aarch64/carbide.root"));
}

#[crate::sqlx_test]
async fn test_dpu_pxe_gets_correct_os_when_machine_is_not_created(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    // This test ensures that when a DPU PXE boots after site-explorer ingestion, but before the
    // managed host is fully configured, we don't confuse it for an ARM host, and we give it
    // carbide.efi (the DPU OS) and *not* scout.efi.
    let env = create_test_env(pool).await;
    let mock_explored_host = MockExploredHost::new(&env, ManagedHostConfig::default());
    let dpu_oob_mac = mock_explored_host.managed_host.dpus[0].oob_mac_address;

    // Ingest the DPU BMC into site explorer
    mock_explored_host
        .discover_dhcp_dpu_bmc(0, |_, _| Ok(()))
        .boxed()
        .await?
        .insert_site_exploration_results()?
        .run_site_explorer_iteration()
        .boxed()
        .await;

    // Discover DHCP from the DPU's OOB
    let dpu_interface_id =
        common::api_fixtures::dpu::dpu_discover_dhcp(&env, &dpu_oob_mac.to_string()).await;

    let instructions = get_pxe_instructions(
        &env,
        dpu_interface_id,
        rpc::forge::MachineArchitecture::Arm,
        Some("Fake Bluefield".to_string()),
    )
    .await;

    assert!(
        !instructions.pxe_script.contains("exit"),
        "should PXE boot, got an exit instruction"
    );
    assert!(
        instructions.pxe_script.contains("aarch64/carbide.efi"),
        "should PXE boot to carbide.efi for DPU agent OS"
    );
    assert!(
        instructions
            .pxe_script
            .contains("bfks=${dpu-cloudinit-url}/user-data"),
        "DPU should fetch its kickstart from the dpu cloud-init prefix"
    );
    assert!(instructions.pxe_script.contains("pxe_uri=[pxe_url]"));
    assert!(!instructions.pxe_script.contains("set nico-service-url"));
    assert!(
        !instructions.pxe_script.contains("scout-cloudinit-url"),
        "the Scout snippet datasource is for hosts, not DPUs"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_pxe_when_machine_is_not_ingested(pool: sqlx::PgPool) -> eyre::Result<()> {
    let env = create_test_env(pool).await;
    let dpu_interface_id = common::api_fixtures::dpu::dpu_discover_dhcp(
        &env,
        &DPU_OOB_MAC_ADDRESS_POOL.allocate().to_string(),
    )
    .await;

    let instructions = get_pxe_instructions(
        &env,
        dpu_interface_id,
        rpc::forge::MachineArchitecture::Arm,
        Some("Fake Host".to_string()),
    )
    .await;

    assert!(
        instructions.pxe_script.contains("exit"),
        "should exit, since we don't know about this machine"
    );
    assert!(
        !instructions.pxe_script.contains("aarch64"),
        "should not PXE boot, since we don't know about this machine"
    );

    let instructions = get_pxe_instructions(
        &env,
        dpu_interface_id,
        rpc::forge::MachineArchitecture::X86,
        None,
    )
    .await;
    assert!(
        instructions.pxe_script.contains("exit"),
        "should exit, since we don't know about this machine"
    );
    assert!(
        !instructions.pxe_script.contains("x86_64/scout.efi"),
        "should not PXE boot, since we don't know about this machine"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_pxe_when_dpu_is_not_ingested(pool: sqlx::PgPool) -> eyre::Result<()> {
    let env = create_test_env(pool).await;
    let dpu_interface_id = common::api_fixtures::dpu::dpu_discover_dhcp(
        &env,
        &DPU_OOB_MAC_ADDRESS_POOL.allocate().to_string(),
    )
    .await;

    let instructions = get_pxe_instructions(
        &env,
        dpu_interface_id,
        rpc::forge::MachineArchitecture::Arm,
        Some("Fake Bluefield".to_string()),
    )
    .await;

    assert!(
        !instructions.pxe_script.contains("exit"),
        "should not exit, since DPUs are allowed to boot"
    );
    assert!(
        instructions.pxe_script.contains("aarch64"),
        "should PXE boot, since DPUs are allowed to boot"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_pxe_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (host_id, _dpu_id) = common::api_fixtures::create_managed_host(&env).await.into();
    let host_interface_id = db::machine_interface::find_by_machine_ids(&env.pool, &[host_id])
        .await
        .unwrap()[&host_id][0]
        .id;
    move_machine_to_needed_state(
        host_id.into(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
        &env.pool,
    )
    .await;

    for (arch, kernel) in [
        (rpc::forge::MachineArchitecture::X86, "x86_64/scout.efi"),
        (rpc::forge::MachineArchitecture::Arm, "aarch64/scout.efi"),
    ] {
        let instructions = get_pxe_instructions(&env, host_interface_id, arch, None).await;
        let script = instructions.pxe_script;
        let mut lines = script.lines();
        for command in [
            "set nico-service-url [pxe_url]",
            "isset ${nico-discovered-pxe-url} && set nico-service-url ${nico-discovered-pxe-url} ||",
        ] {
            assert!(
                lines.any(|line| line == command),
                "{arch:?}: missing or out of order: {command}\n{script}"
            );
        }
        assert!(
            lines.any(|line| {
                line.starts_with("kernel ")
                    && line.contains(kernel)
                    && line.contains(
                        "server_uri=[api_url] pxe_uri=${nico-service-url} ds=nocloud;s=${scout-cloudinit-url}",
                    )
            }),
            "{arch:?}: missing Scout kernel after URL setup\n{script}"
        );
    }

    move_machine_to_needed_state(
        host_id.into(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
        &env.pool,
    )
    .await;

    let instructions = get_pxe_instructions(
        &env,
        host_interface_id,
        rpc::forge::MachineArchitecture::X86,
        None,
    )
    .await;
    assert!(instructions.pxe_script.contains("x86_64/scout.efi"));

    move_machine_to_needed_state(
        host_id.into(),
        &ManagedHostState::BootConfiguring {
            desired_version: ConfigVersion::new(7),
            desired_boot_interface: MachineBootInterfaceTarget::MacOnly(
                "02:00:00:00:00:01".parse().unwrap(),
            ),
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::SetBootOrder {
                set_boot_order_info: SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::SetBootOrder,
                    retry_count: 0,
                },
            },
        },
        &env.pool,
    )
    .await;

    let instructions = get_pxe_instructions(
        &env,
        host_interface_id,
        rpc::forge::MachineArchitecture::X86,
        None,
    )
    .await;
    assert!(instructions.pxe_script.contains("x86_64/scout.efi"));

    // Activation returns to Scout so its reboot report and fresh NIC inventory
    // can finish the admitted workflow rather than booting a tenant image.
    let mut operation = model::test_support::nic_firmware::operation();
    operation.targets[0].receipt = Some(
        carbide_libmlx_model::firmware::operation::FirmwareOperation {
            operation_id: operation.operation_id.clone(),
            state: carbide_libmlx_model::firmware::operation::FirmwareOperationState::Complete,
            phase: None,
            report: carbide_libmlx_model::firmware::result::FirmwareFlashReport {
                flashed: true,
                expected_version: Some("1.2.3".into()),
                ..Default::default()
            },
            diagnostic: None,
        },
    );
    operation.phase = model::machine::nic_firmware::NicFirmwarePhase::Rebooting {
        started_at: chrono::Utc::now(),
        last_attempt_at: None,
    };
    operation
        .validate()
        .expect("completed burns authorize activation");
    move_machine_to_needed_state(
        host_id.into(),
        &ManagedHostState::NicFirmwareUpdating { operation },
        &env.pool,
    )
    .await;
    let instructions = get_pxe_instructions(
        &env,
        host_interface_id,
        rpc::forge::MachineArchitecture::X86,
        None,
    )
    .await;
    assert!(instructions.pxe_script.contains("x86_64/scout.efi"));

    for reprovision_state in [
        HostReprovisionState::CheckingFirmwareV2 {
            firmware_type: None,
            firmware_number: None,
        },
        HostReprovisionState::WaitingForManualUpgrade {
            manual_upgrade_started: Utc::now(),
        },
        HostReprovisionState::NewFirmwareReportedWait {
            final_version: "28.47.2682".to_string(),
            firmware_type: FirmwareComponentType::Cx7,
            firmware_number: None,
            previous_reset_time: Some(Utc::now().timestamp()),
            reset_retry_count: 0,
        },
    ] {
        let state = ManagedHostState::HostReprovision {
            reprovision_state,
            retry_count: 0,
        };
        move_machine_to_needed_state(host_id.into(), &state, &env.pool).await;

        let instructions = get_pxe_instructions(
            &env,
            host_interface_id,
            rpc::forge::MachineArchitecture::X86,
            None,
        )
        .await;
        assert!(
            instructions.pxe_script.contains("x86_64/scout.efi"),
            "a host in {state:?} must boot Scout: {}",
            instructions.pxe_script
        );
    }

    move_machine_to_needed_state(
        host_id.into(),
        &ManagedHostState::WaitingForCleanup {
            cleanup_state: model::machine::CleanupState::Init,
            cleanup_context: CleanupContext::Deprovision,
        },
        &env.pool,
    )
    .await;

    let instructions = get_pxe_instructions(
        &env,
        host_interface_id,
        rpc::forge::MachineArchitecture::X86,
        Some("Fake X86 Host".to_string()),
    )
    .await;
    assert!(instructions.pxe_script.contains("x86_64/scout.efi"));
}

#[crate::sqlx_test]
async fn test_pxe_instance(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let host_interface = mh.host().first_interface(&env.pool.clone()).await;

    mh.instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    move_machine_to_needed_state(
        mh.host().id.into(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::HostReprovision {
                reprovision_state: HostReprovisionState::NewFirmwareReportedWait {
                    final_version: "28.47.2682".to_string(),
                    firmware_type: FirmwareComponentType::Cx7,
                    firmware_number: None,
                    previous_reset_time: Some(Utc::now().timestamp()),
                    reset_retry_count: 0,
                },
            },
        },
        &env.pool,
    )
    .await;

    let instructions = host_interface
        .get_pxe_instructions(rpc::forge::MachineArchitecture::X86)
        .await;
    assert!(
        instructions.pxe_script.contains("x86_64/scout.efi"),
        "an assigned host waiting for firmware must boot Scout: {}",
        instructions.pxe_script
    );

    // Booting Scout must preserve the pending one-time tenant provisioning script.
    move_machine_to_needed_state(
        mh.host().id.into(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
        &env.pool,
    )
    .await;

    let instructions = host_interface
        .get_pxe_instructions(rpc::forge::MachineArchitecture::X86)
        .await;

    assert_eq!(
        instructions.pxe_script,
        "set nico-retry-provisioning 1\nSomeRandomiPxe"
    );
}

/// Tenant firmware takes priority over an existing operator boot override from
/// allocation commit. The tenant's one-time script is still owed after handoff.
#[crate::sqlx_test]
async fn tenant_firmware_preserves_ipxe_override_and_one_time_script(pool: sqlx::PgPool) {
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::with_config(idle_config())).await;
    let host = create_ready_host_for_nic_firmware(&env).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    set_tenant_nic_firmware_profile(&env, Some("tenant-boot")).await;
    let iface = host.host().db_machine(&env.pool).await.status.interfaces[0].id;
    let boot = || get_pxe_instructions(&env, iface, rpc::forge::MachineArchitecture::X86, None);
    let override_script = "echo operator boot override";
    env.api
        .set_machine_boot_override(tonic::Request::new(rpc::forge::MachineBootOverride {
            machine_interface_id: Some(iface),
            custom_pxe: Some(override_script.into()),
            custom_user_data: None,
        }))
        .await
        .unwrap();
    assert_eq!(boot().await.pxe_script, override_script);

    // Before the first controller pass the host still reports Ready, but this
    // boot already belongs to the newly enrolled allocation.
    let request = tenant_firmware_allocation_request(&host, segment, FIXTURE_TENANT_ORG_ID);
    let instance_id = env
        .api
        .allocate_instance(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    assert!(boot().await.pxe_script.contains("x86_64/scout.efi"));
    env.run_machine_state_controller_iteration_until_state_condition(&host.id, 5, |machine| {
        matches!(machine.current_state(), ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware { instance_id: owner, .. },
        } if *owner == instance_id)
    })
    .await;
    assert!(boot().await.pxe_script.contains("x86_64/scout.efi"));

    // Resume at the post-check state to isolate which script the public PXE
    // endpoint serves. The retained override takes precedence until cleared.
    move_machine_to_needed_state(
        host.host().id.into(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
        &env.pool,
    )
    .await;
    assert_eq!(boot().await.pxe_script, override_script);
    env.api
        .clear_machine_boot_override(tonic::Request::new(iface))
        .await
        .unwrap();
    assert_eq!(
        boot().await.pxe_script,
        "set nico-retry-provisioning 1\nSomeRandomiPxe"
    );
    assert!(
        !db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .unwrap()
            .use_custom_pxe_on_boot
    );
}

/// A release can commit while the host still reports Assigned/Ready. Serialize
/// the PXE decision with that release for both independent tenant boot modes.
#[crate::sqlx_test]
async fn releasing_instance_boots_scout_instead_of_tenant_ipxe(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let arch = rpc::forge::MachineArchitecture::X86;
    for every_boot in [false, true] {
        let host = common::api_fixtures::create_managed_host(&env).await;
        let interface = host.host().first_interface(&env.pool).await;
        let owner = create_instance(&env, &host, every_boot, segment).await;
        if every_boot {
            // Consume the initial one-time instruction so this case relies on
            // the independent every-boot setting.
            assert_eq!(
                interface.get_pxe_instructions(arch).await.pxe_script,
                "set nico-retry-provisioning 1\nSomeRandomiPxe"
            );
        }

        let mut release = env.db_txn().await;
        db::instance::mark_as_deleted(owner.id, release.as_mut())
            .await
            .unwrap();
        let release_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(release.as_mut())
            .await
            .unwrap();
        let boot = interface.get_pxe_instructions(arch);
        tokio::pin!(boot);
        pending_at(boot.as_mut(), &env.pool, release_pid, "FOR UPDATE OF i").await;
        release.commit().await.unwrap();

        let instructions = boot.await;
        assert!(
            instructions.pxe_script.contains("x86_64/scout.efi"),
            "every_boot={every_boot}: {}",
            instructions.pxe_script
        );
        assert_eq!(
            owner.db_instance(&env.pool).await.use_custom_pxe_on_boot,
            !every_boot
        );
    }
}

#[crate::sqlx_test]
async fn test_cloud_init_when_machine_is_not_created(pool: sqlx::PgPool) {
    let env = common::api_fixtures::create_test_env(pool).await;

    let mac_address = "FF:FF:FF:FF:FF:FF".to_string();
    let _ = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(&mac_address, "192.0.2.1").tonic_request())
        .await
        .unwrap()
        .into_inner();

    // Interface is created. Let's fetch interface id.
    let interfaces = db::machine_interface::find_by_mac_address(
        &env.pool,
        mac_address.parse::<MacAddress>().unwrap(),
    )
    .await
    .unwrap();

    assert_eq!(interfaces.len(), 1);

    let cloud_init_cfg = env
        .api
        .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest {
            ip: interfaces[0].addresses[0].to_string(),
        }))
        .await
        .expect("get_cloud_init_instructions returned an error")
        .into_inner();

    assert!(cloud_init_cfg.discovery_instructions.is_some());
}

/// Verifies cloud-init discovery instructions carry configured DPU provisioning values.
#[crate::sqlx_test]
async fn test_cloud_init_uses_configured_dpu_provisioning_values(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.dpu_config.num_of_vfs = 64;
    config.dpu_config.bootstrap_ca_source = BootstrapCaSource::Embedded;
    config
        .vmaas_config
        .as_mut()
        .expect("test config should include VMaaS settings")
        .hbn_reps = Some("pf0hpf,pf0vf0,pf0vf2".to_string());
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    // Discover an unassigned interface so the API returns discovery instructions.
    let mac_address = "FF:FF:FF:FF:FF:FE".to_string();
    env.api
        .discover_dhcp(DhcpDiscovery::builder(&mac_address, "192.0.2.1").tonic_request())
        .await
        .unwrap();

    // Look up the allocated IP address to request cloud-init instructions.
    let interfaces = db::machine_interface::find_by_mac_address(
        &env.pool,
        mac_address.parse::<MacAddress>().unwrap(),
    )
    .await
    .unwrap();

    let cloud_init_cfg = env
        .api
        .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest {
            ip: interfaces[0].addresses[0].to_string(),
        }))
        .await
        .expect("get_cloud_init_instructions returned an error")
        .into_inner();

    // The configured value should pass through to carbide-pxe unchanged.
    let discovery_instructions = cloud_init_cfg
        .discovery_instructions
        .expect("expected discovery instructions");
    assert_eq!(
        discovery_instructions.hbn_reps.as_deref(),
        Some("pf0hpf,pf0vf0,pf0vf2")
    );
    assert_eq!(discovery_instructions.num_of_vfs, Some(64));
    assert_eq!(
        discovery_instructions.bootstrap_ca_source,
        rpc::forge::BootstrapCaSource::Embedded as i32
    );
}

#[crate::sqlx_test]
async fn test_cloud_init_after_dpu_update(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let (_host_id, dpu_id) = common::api_fixtures::create_managed_host(&env).await.into();
    move_machine_to_needed_state(
        dpu_id.into(),
        &ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(dpu_id, DpuInitState::Init)]),
            },
        },
        &env.pool,
    )
    .await;

    // Interface is created. Let's fetch interface id.
    let machine = env.find_machine(&dpu_id).await.remove(0);
    assert_eq!(machine.status.as_ref().unwrap().interfaces.len(), 1);

    let cloud_init_cfg = env
        .api
        .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest {
            ip: machine.status.as_ref().unwrap().interfaces[0].address[0].clone(),
        }))
        .await
        .expect("get_cloud_init_instructions returned an error")
        .into_inner();

    assert!(cloud_init_cfg.discovery_instructions.is_some());
}

/// Helper to create a test env with external URL overrides configured.
async fn create_env_with_external_urls(pool: sqlx::PgPool) -> TestEnv {
    let mut config = get_config();
    config.external_api_url = Some("https://10.99.0.1:1079".to_string());
    config.external_pxe_url = Some("http://10.99.0.1:8080".to_string());
    config.external_static_pxe_url = Some("http://10.99.0.1:8081".to_string());
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await
}

/// Preallocate a static interface on the static-assignments segment and
/// return its interface ID plus the IP address used.
async fn preallocate_external_interface(
    env: &TestEnv,
    mac: &str,
    ip: &str,
) -> (MachineInterfaceId, String) {
    let mac_address: MacAddress = mac.parse().unwrap();
    let ip_addr: std::net::IpAddr = ip.parse().unwrap();

    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine_interface::preallocate_machine_interface(&mut txn, mac_address, ip_addr, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    // Look up the interface ID that was created.
    let interfaces = db::machine_interface::find_by_mac_address(&env.pool, mac_address)
        .await
        .unwrap();

    assert_eq!(
        interfaces.len(),
        1,
        "expected exactly one interface for MAC {mac}"
    );
    (interfaces[0].id, ip.to_string())
}

#[crate::sqlx_test]
async fn test_boot_instruction_pxe_url_selection(pool: sqlx::PgPool) {
    let env = create_env_with_external_urls(pool).await;
    let (_, external_ip) =
        preallocate_external_interface(&env, "AA:BB:CC:DD:EE:01", "10.99.0.50").await;

    let mac = "AA:BB:CC:DD:EE:03";
    env.api
        .discover_dhcp(DhcpDiscovery::builder(mac, "192.0.2.1").tonic_request())
        .await
        .unwrap();
    let interfaces = db::machine_interface::find_by_mac_address(&env.pool, mac.parse().unwrap())
        .await
        .unwrap();
    assert_eq!(interfaces.len(), 1);
    let internal_ip = interfaces[0].addresses[0].to_string();

    let mut api = TestApiBuilder::new(
        env.pool.clone(),
        env.common_pools.clone(),
        env.api.work_lock_manager_handle.clone(),
    )
    .with_runtime_config(env.config.clone())
    .build();

    let service_url = Some("http://Boot.Example:8080/");
    let external_url = Some("http://10.99.0.1:8080");
    for (scenario, client_ip, service_url, external_pxe_url, expect) in [
        (
            "internal uses service URL",
            &internal_ip,
            service_url,
            external_url,
            service_url,
        ),
        (
            "external without override uses service URL",
            &external_ip,
            service_url,
            None,
            service_url,
        ),
        (
            "external override takes precedence",
            &external_ip,
            service_url,
            external_url,
            external_url,
        ),
        (
            "empty external override retains precedence",
            &external_ip,
            service_url,
            Some(""),
            Some(""),
        ),
        (
            "omitted service URL leaves field absent",
            &internal_ip,
            None,
            external_url,
            None,
        ),
        (
            "empty service URL leaves field absent",
            &internal_ip,
            Some(""),
            external_url,
            None,
        ),
    ] {
        let config = Arc::make_mut(&mut api.runtime_config);
        config.nico_pxe_service_url = service_url.map(str::to_owned);
        config.external_pxe_url = external_pxe_url.map(str::to_owned);

        let pxe = api
            .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
                arch: rpc::forge::MachineArchitecture::X86 as i32,
                client_ip: Some(client_ip.clone()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let cloud_init = api
            .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest {
                ip: client_ip.clone(),
            }))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(pxe.pxe_url_override.as_deref(), expect, "{scenario} (PXE)");
        assert_eq!(
            cloud_init.pxe_url_override.as_deref(),
            expect,
            "{scenario} (cloud-init)"
        );
        assert!(cloud_init.discovery_instructions.is_some(), "{scenario}");

        let is_external = client_ip == &external_ip;
        let api_override = is_external.then_some("https://10.99.0.1:1079");
        let static_override = is_external.then_some("http://10.99.0.1:8081");
        assert_eq!(pxe.api_url_override.as_deref(), api_override, "{scenario}");
        assert_eq!(
            cloud_init.api_url_override.as_deref(),
            api_override,
            "{scenario}"
        );
        assert_eq!(
            pxe.static_pxe_url_override.as_deref(),
            static_override,
            "{scenario}"
        );
    }
}

#[crate::sqlx_test]
async fn test_boot_instructions_reject_static_assignment_decode_failure(pool: sqlx::PgPool) {
    let env = create_env_with_external_urls(pool).await;
    let (_, ip) = preallocate_external_interface(&env, "AA:BB:CC:DD:EE:04", "10.99.0.52").await;

    // Corrupt the anchor after allocation so both requests reach the URL lookup.
    // Decoding leaves the transaction usable, so omitting overrides can look successful.
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'unsupported' WHERE name = $1")
        .bind(db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME)
        .execute(&env.pool)
        .await
        .unwrap();

    for (operation, result) in [
        (
            "PXE",
            env.api
                .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
                    arch: rpc::forge::MachineArchitecture::X86 as i32,
                    client_ip: Some(ip.clone()),
                    ..Default::default()
                }))
                .await
                .map(|_| ()),
        ),
        (
            "cloud-init",
            env.api
                .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest {
                    ip,
                }))
                .await
                .map(|_| ()),
        ),
    ] {
        let status = result.expect_err("a failed anchor lookup must reject boot instructions");
        assert_eq!(
            status.code(),
            tonic::Code::Internal,
            "{operation}: {status}"
        );
        let error = status
            .source()
            .and_then(|source| source.downcast_ref::<crate::errors::CarbideErrorWithLocation>())
            .expect("boot-instruction failure should preserve its source");
        let crate::CarbideError::DBError(annotated) = &error.error else {
            panic!("{operation}: expected DBError, got {error:?}");
        };
        assert!(
            matches!(&annotated.source, sqlx::Error::ColumnDecode { index, .. }
                if index == "\"allocation_strategy\""),
            "{operation}: {error:?}"
        );
    }
}

#[crate::sqlx_test]
async fn test_boot_instructions_without_static_assignments_omit_url_overrides(pool: sqlx::PgPool) {
    let env = create_env_with_external_urls(pool).await;
    let (interface_id, ip) =
        preallocate_external_interface(&env, "AA:BB:CC:DD:EE:05", "10.99.0.53").await;

    // Keep the interface's segment, but remove the well-known anchor name.
    sqlx::query("UPDATE network_segments SET name = 'legacy-static' WHERE name = $1")
        .bind(db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME)
        .execute(&env.pool)
        .await
        .unwrap();

    let pxe = get_pxe_instructions(
        &env,
        interface_id,
        rpc::forge::MachineArchitecture::X86,
        None,
    )
    .await;
    assert_eq!(pxe.api_url_override, None);
    assert_eq!(pxe.pxe_url_override, None);
    assert_eq!(pxe.static_pxe_url_override, None);

    let cloud_init = env
        .api
        .get_cloud_init_instructions(tonic::Request::new(CloudInitInstructionsRequest { ip }))
        .await
        .expect("an absent anchor must allow cloud-init instructions")
        .into_inner();
    assert!(cloud_init.discovery_instructions.is_some());
    assert_eq!(cloud_init.api_url_override, None);
    assert_eq!(cloud_init.pxe_url_override, None);
}

// carbide-pxe identifies the booting machine by the client IP it observed
// and forwards it to carbide-api. An IP that doesn't map to any interface
// in machine_interface_addresses should NotFound cleanly. (The happy path
// -- known IP resolves to the right interface -- is exercised by every
// other test in this module that calls get_pxe_instructions, since the
// helper now goes through the client_ip lookup.)
#[crate::sqlx_test]
async fn test_pxe_instructions_unknown_client_ip_returns_not_found(pool: sqlx::PgPool) {
    let env = create_env_with_external_urls(pool).await;

    let result = env
        .api
        .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
            arch: rpc::forge::MachineArchitecture::X86 as i32,
            product: None,
            client_ip: Some("203.0.113.99".to_string()),
            ..Default::default()
        }))
        .await;

    let status = result.expect_err("expected NotFound for unknown client_ip");
    assert_eq!(status.code(), tonic::Code::NotFound, "got: {status:?}");
}
