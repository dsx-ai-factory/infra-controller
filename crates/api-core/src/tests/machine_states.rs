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
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use ::rpc::measured_boot::FromGrpc;
use base64::prelude::*;
use carbide_machine_controller::handler::MachineStateHandlerBuilder;
use carbide_machine_controller::metrics::MachineMetrics;
use carbide_redfish::libredfish::test_support::{
    RedfishSim, RedfishSimAction, RedfishSimPlatformAction,
};
use carbide_site_explorer::MachineCreator;
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_utils::arch::CpuArchitecture;
use carbide_uuid::machine::{
    AsMachineId, DpuMachineId, HostMachineId, MachineId, MachineIdSubtypeTrait,
};
use carbide_uuid::machine_validation::MachineValidationId;
use chrono::{Duration, Utc};
use common::api_fixtures::dpu::{
    create_dpu_machine, create_dpu_machine_in_waiting_for_network_install,
};
use common::api_fixtures::host::{host_discover_dhcp, host_discover_machine, host_uefi_setup};
use common::api_fixtures::network_segment::{
    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY, FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY,
    create_host_inband_network_segment,
};
use common::api_fixtures::{
    TestEnv, TestManagedHost, create_managed_host, create_managed_host_with_config,
    create_test_env, create_test_env_with_overrides, get_config, network_configured_with_health,
    simulate_hardware_health_report,
};
use db::TransactionVending as _;
use health_report::{HealthAlertClassification, HealthProbeAlert, HealthProbeId, HealthReport};
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use measured_boot::bundle::MeasurementBundle;
use measured_boot::pcr::PcrRegisterValue;
use measured_boot::records::MeasurementBundleState;
use measured_boot::report::MeasurementReport;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::dpa_interface::{DpaInterfaceType, NewDpaInterface};
use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
use model::hardware_info::TpmEkCertificate;
use model::machine::health_override::HARDWARE_HEALTH_OVERRIDE_PREFIX;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    BiosConfigInfo, BiosConfigState, BomValidating, BomValidatingContext, CleanupContext,
    CleanupState, CreateBossVolumeContext, CreateBossVolumeState, DpuDiscoveringState,
    DpuInitState, DpuReprovisionStates, FailureCause, FailureDetails, FailureSource,
    HostPlatformConfigurationState, InstallDpuOsState, InstanceState, LockdownMode,
    MachineLastRebootRequested, MachineLastRebootRequestedMode, MachineMaintenanceOperation,
    MachineState, MachineValidatingState, MachineValidationContext, ManagedHostState,
    MeasuringState, PowerState, ReadyBootConfigPostLockAction, ReadyBootConfigState,
    ReadyBootLockdownRecovery, ReadyBootLockdownStage, ResetState, SecureEraseBossContext,
    SecureEraseBossState, SetBootOrderInfo, SetBootOrderState, SetSecureBootState,
    SpdmMeasuringState, StateMachineArea, ValidationState,
};
use model::machine_boot_interface::{BootInterfaceSelectionSource, MachineBootInterfaceTarget};
use model::machine_validation::MachineValidationState;
use model::network_segment::NetworkSegmentType;
use model::site_explorer::{EndpointExplorationReport, ExploredDpu, ExploredManagedHost};
use model::test_support::{DpuConfig, ManagedHostConfig};
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    HealthReportEntry, InsertMachineHealthReportRequest, MachineDiscoveryInfo, TpmCaCert,
    TpmCaCertId,
};
use rpc::forge_agent_control_response::{Action, LegacyAction};
use rpc::{DiscoveryData, DiscoveryInfo};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerError};
use tonic::{Code, Request};

use crate::cfg::file::DpuConfig as InitialDpuConfig;
use crate::measured_boot::convert_vec;
use crate::test_support::fixture_config::{
    DpuConfigExt as _, FixtureDefault as _, ManagedHostConfigExt as _,
};
use crate::test_support::tpm::TEST_TPM;
use crate::tests::common;
use crate::tests::common::api_fixtures::dpu::{
    TEST_DOCA_HBN_VERSION, TEST_DOCA_TELEMETRY_VERSION, TEST_DPU_AGENT_VERSION,
};
use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, single_interface_network_config,
};
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_managed_host_with_ek, discovery_completed, forge_agent_control,
    on_demand_machine_validation, update_time_params,
};
use crate::tests::common::attestation::spdm_attestation_run_to_failed_then_to_success;
use crate::tests::instance_ipxe_behaviors::create_instance;

async fn discover_dpu_bmc_ip_for_machine_creator_state_test(
    env: &TestEnv,
    bmc_mac_address: MacAddress,
) -> Result<IpAddr, Box<dyn std::error::Error>> {
    let response = env
        .api
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(bmc_mac_address, "192.0.1.1")
                .vendor_string("NVIDIA/BF/BMC")
                .tonic_request(),
        )
        .await?
        .into_inner();

    Ok(response.address.parse()?)
}

// Verify the group-sync property of `db::machine::try_update_network_config`,
// where any write to a row in the host's group (the host or any of its DPUs)
// updates that row's content + version, AND fans the version bump out to every
// other row in the "group", after which, the host + all of its DPUs network
// config version are the same.
#[crate::sqlx_test]
async fn test_managed_host_network_config_group_sync(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // After ingestion brings the host to Ready, network_configured fixture
    // calls have caught DPU observations up to their (per-DPU) expected
    // versions, so sync is true at this point.
    let mut txn = env.db_txn().await;
    let snapshot = mh.snapshot(&mut txn).await;
    assert!(
        snapshot.managed_host_network_config_version_synced(),
        "sync should be true after ingestion brings DPU observations up to expected version"
    );

    // Bump the HOST's network_config (write the same content back). The
    // group-sync helper should also bump each DPU's version to the same
    // new value.
    let host_before = mh.host().db_machine(&mut txn).await;
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &mh.id,
            host_before.network_config.version,
            &host_before.network_config.value,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    let host_after_host_write = mh.host().db_machine(&env.pool).await;
    let dpu_after_host_write = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        host_after_host_write.network_config.version, dpu_after_host_write.network_config.version,
        "group-sync: DPU's version should match host's after a host write"
    );
    assert_ne!(
        host_after_host_write.network_config.version, host_before.network_config.version,
        "host's version should have advanced"
    );

    // Sync should now be false; the DPU's expected has bumped (via the
    // machine group bump), but its observation still reports the older
    // version.
    let snapshot = mh.snapshot(&mut env.db_reader()).await;
    assert!(
        !snapshot.managed_host_network_config_version_synced(),
        "sync should be false after the group bump until the DPU agent reports the new version"
    );

    // Simulate the DPU agent polling, applying, and reporting back.
    common::api_fixtures::network_configured(&env, &mh.dpu_ids).await;
    let mut txn = env.db_txn().await;
    let snapshot = mh.snapshot(&mut txn).await;
    assert!(
        snapshot.managed_host_network_config_version_synced(),
        "sync should flip back to true after the agent reports the new version"
    );

    // And now the converse direction -- bump a DPU's row (the shape of
    // machine_discovery's loopback_ip allocation). The group-sync helper
    // fans that bump out to the host's row too, keeping versions equal.
    let dpu_before_dpu_write = mh.dpu().db_machine(&mut txn).await;
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &dpu_before_dpu_write.id,
            dpu_before_dpu_write.network_config.version,
            &dpu_before_dpu_write.network_config.value,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    let host_after_dpu_write = mh.host().db_machine(&env.pool).await;
    let dpu_after_dpu_write = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        host_after_dpu_write.network_config.version, dpu_after_dpu_write.network_config.version,
        "group-sync: host's version should match DPU's after a DPU write"
    );

    // Sync flips to false again, since the DPU's expected just advanced
    // beyond what it most recently observed.
    let snapshot = mh.snapshot(&mut env.db_reader()).await;
    assert!(
        !snapshot.managed_host_network_config_version_synced(),
        "sync should be false after a DPU-row write bumps the group"
    );
}

#[crate::sqlx_test]
async fn rejected_machine_network_config_stops_before_transition(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let instance = create_instance(&env, &mh, false, segment_id).await;
    let host_id: HostMachineId = mh.id.into();

    for state in [
        ManagedHostState::Assigned {
            instance_state: InstanceState::SwitchToAdminNetwork,
        },
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForNetworkSegmentToBeReady,
        },
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance,
        },
    ] {
        let mut txn = env.db_txn().await;
        db::machine::update_state(&mut txn, &host_id, &state)
            .await
            .unwrap();
        let mut snapshot = mh.snapshot(&mut txn).await;
        let host_network = snapshot.host_snapshot.network_config.clone();
        let dpu_network = mh.dpu().db_machine(&mut txn).await.network_config;
        txn.commit().await.unwrap();

        // A network-only write invalidates the prerequisite, even though the
        // controller-state version still matches the handler's snapshot.
        let mut txn = env.db_txn().await;
        assert_eq!(
            db::machine::try_update_network_config(
                &mut txn,
                &host_id,
                host_network.version,
                &host_network.value,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        txn.commit().await.unwrap();
        let winning_version = db::machine::get_network_config(&env.pool, &host_id)
            .await
            .unwrap()
            .version;

        let mut services = env.machine_state_handler_services();
        let mut site_config = env.config.machine_state_handler_site_config();
        site_config.ewethers_enabled = false;
        site_config.restart_ovs_on_use_admin_network_change = true;
        services.site_config = Arc::new(site_config);
        let mut metrics = MachineMetrics::default();
        let mut pending_db_writes = DbWriteBatch::new();
        let mut ctx = StateHandlerContext {
            deadline: tokio::time::Instant::now()
                + services
                    .site_config
                    .machine_state_controller
                    .controller
                    .max_object_handling_time,
            services: &mut services,
            metrics: &mut metrics,
            pending_db_writes: &mut pending_db_writes,
        };
        let result = env
            .machine_state_handler
            .handle_object_state(&host_id, &mut snapshot, &state, &mut ctx)
            .await;
        assert!(
            matches!(result, Err(StateHandlerError::IterationInvalidated { .. })),
            "{state} must not return a transition after its network write was rejected"
        );

        let host = mh.host().db_machine(&env.pool).await;
        let dpu = mh.dpu().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &state);
        assert_eq!(host.network_config.value, host_network.value);
        assert_eq!(host.network_config.version, winning_version);
        assert_eq!(dpu.network_config.value, dpu_network.value);
        assert_eq!(dpu.network_config.version, winning_version);
        assert_eq!(
            db::instance::find_id_by_machine_id(&env.pool, &host_id)
                .await
                .unwrap(),
            Some(instance.id),
            "{state} must retain the Instance after its network write was rejected"
        );
    }
}

#[crate::sqlx_test]
async fn rejected_dpa_network_config_rolls_back_before_transition(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    create_instance(&env, &mh, false, segment_id).await;
    let host_id: HostMachineId = mh.id.into();

    let mut txn = env.db_txn().await;
    for (mac_address, pci_name) in [
        ("00:11:22:33:44:55", "0000:cc:00.0"),
        ("00:11:22:33:44:66", "0000:dd:00.0"),
    ] {
        db::dpa_interface::persist(
            NewDpaInterface {
                machine_id: host_id,
                mac_address: mac_address.parse().unwrap(),
                device_type: "SuperNIC".to_string(),
                pci_name: pci_name.to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Svpc,
                interface_name: None,
            },
            &mut txn,
        )
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();

    for instance_state in [
        InstanceState::SwitchToAdminNetwork,
        InstanceState::DpaProvisioning,
    ] {
        let state = ManagedHostState::Assigned { instance_state };
        let mut txn = env.db_txn().await;
        db::machine::update_state(&mut txn, &host_id, &state)
            .await
            .unwrap();
        let mut snapshot = mh.snapshot(&mut txn).await;
        snapshot.dpa_interface_snapshots =
            db::dpa_interface::find_by_machine_id(&mut *txn, host_id, Default::default())
                .await
                .unwrap();
        let host_network = snapshot.host_snapshot.network_config.clone();
        txn.commit().await.unwrap();

        // The first card can apply. Advance the second after loading the snapshot
        // so its rejection must discard the first card's write (and the host's
        // admin-network write in `SwitchToAdminNetwork`).
        let second = &snapshot.dpa_interface_snapshots[1];
        let mut txn = env.db_txn().await;
        assert_eq!(
            db::dpa_interface::try_update_network_config(
                &mut txn,
                &second.id,
                second.network_config.version,
                &second.network_config.value,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(second.id)
        );
        txn.commit().await.unwrap();

        let mut services = env.machine_state_handler_services();
        let mut site_config = env.config.machine_state_handler_site_config();
        site_config.ewethers_enabled = true;
        services.site_config = Arc::new(site_config);
        let mut metrics = MachineMetrics::default();
        let mut pending_db_writes = DbWriteBatch::new();
        let mut ctx = StateHandlerContext {
            deadline: tokio::time::Instant::now()
                + services
                    .site_config
                    .machine_state_controller
                    .controller
                    .max_object_handling_time,
            services: &mut services,
            metrics: &mut metrics,
            pending_db_writes: &mut pending_db_writes,
        };
        let result = env
            .machine_state_handler
            .handle_object_state(&host_id, &mut snapshot, &state, &mut ctx)
            .await;
        assert!(
            matches!(result, Err(StateHandlerError::IterationInvalidated { .. })),
            "{state} must reject the stale DPA network configuration"
        );

        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &state);
        assert_eq!(host.network_config.value, host_network.value);
        assert_eq!(host.network_config.version, host_network.version);
        let expected_versions = [
            snapshot.dpa_interface_snapshots[0]
                .network_config
                .version
                .version_nr(),
            snapshot.dpa_interface_snapshots[1]
                .network_config
                .version
                .version_nr()
                + 1,
        ];
        for (before, expected_version) in snapshot
            .dpa_interface_snapshots
            .iter()
            .zip(expected_versions)
        {
            let card = db::dpa_interface::find_by_ids(&env.pool, &[before.id], false)
                .await
                .unwrap()
                .pop()
                .expect("DPA interface exists");
            assert_eq!(card.network_config.value, before.network_config.value);
            assert_eq!(
                card.network_config.version.version_nr(),
                expected_version,
                "{state}: card {}",
                before.id
            );
        }
    }
}

// Per-DPU network-config sync is rooted in the host-level
// `network_config.version`, not the DPU's own row version.
// carbide-api serves `host.version` to carbide-dpu-agent as
// `managed_host_config_version`, and the agent echoes it back
// as its observation; this just makes sure the host-level
// verison is looked at, and the DPU-level version is ignored.
#[crate::sqlx_test]
async fn test_managed_host_network_config_sync_host_version(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // Do a baseline check that the initial ingestion
    // `network_configured` brought DPU observations up
    // to host.version, meaning things shold be in sync.
    let mut txn = env.db_txn().await;
    let snapshot = mh.snapshot(&mut txn).await;
    assert!(
        snapshot.managed_host_network_config_version_synced(),
        "sync should be true after ingestion"
    );

    // Now, bump just the DPU row's `network_config_version` via
    // a direct raw UPDATE (and bypassing `try_update_network_config`).
    // The idea is this shouldn't matter, since we're looking at the
    // host-level version.
    let dpu_before = mh.dpu().db_machine(&mut txn).await;
    let host_before = mh.host().db_machine(&mut txn).await;
    let drifted_dpu_version = dpu_before.network_config.version.increment();
    sqlx::query("UPDATE machines SET network_config_version = $1 WHERE id = $2")
        .bind(drifted_dpu_version)
        .bind(dpu_before.id)
        .execute(txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let host_after = mh.host().db_machine(&env.pool).await;
    let dpu_after = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        host_after.network_config.version, host_before.network_config.version,
        "raw DPU update should leave host.version untouched"
    );
    assert_ne!(
        dpu_after.network_config.version, host_after.network_config.version,
        "dpu.row.version is now ahead of host.version"
    );

    // The observation version should still equal the host.version,
    // so things should still be in sync!
    let snapshot = mh.snapshot(&mut env.db_reader()).await;
    assert!(
        snapshot.managed_host_network_config_version_synced(),
        "sync should be true because observation == host.version, even though dpu.row.version is ahead"
    );
}

// A freshly-created host defaults to admin (`use_admin_network` = true);
// flipping the host-level `network_config.use_admin_network` to false
// must be reflected by `ManagedHostStateSnapshot::use_admin_network()`.
#[crate::sqlx_test]
async fn test_use_admin_network_reads_host_network_config(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    let mut txn = env.db_txn().await;
    let snapshot = mh.snapshot(&mut txn).await;
    assert!(
        snapshot.use_admin_network(),
        "fresh host should default to admin network"
    );

    let host = mh.host().db_machine(&mut txn).await;
    let mut netconf = host.network_config.value.clone();
    netconf.use_admin_network = Some(false);
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &mh.id,
            host.network_config.version,
            &netconf,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    let snapshot = mh.snapshot(&mut env.db_reader()).await;
    assert!(
        !snapshot.use_admin_network(),
        "host with network_config.use_admin_network=false should report tenant"
    );
}

#[crate::sqlx_test]
async fn test_dpu_and_host_till_ready(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(
        !mh.host()
            .db_machine(&env.pool)
            .await
            .config
            .dpf
            .used_for_ingestion
    );
    for i in 0..mh.dpu_ids.len() {
        let dpu = mh.dpu_n(i).db_machine(&env.pool).await;
        assert!(!dpu.config.dpf.used_for_ingestion);
    }

    assert!(matches!(dpu.current_state(), ManagedHostState::Ready));

    let carbide_machines_per_state = env.test_meter.parsed_metrics("carbide_machines_per_state");

    assert!(carbide_machines_per_state.contains(&(
        "{fresh=\"true\",state=\"ready\",substate=\"\"}".to_string(),
        "3".to_string()
    )));

    let expected_states_entered = &[
        (
            r#"{state="dpunotready",substate="waitingfornetworkconfig"}"#,
            1,
        ),
        (
            r#"{state="dpunotready",substate="waitingforplatformconfiguration"}"#,
            1,
        ),
        (r#"{state="hostnotready",substate="discovered"}"#, 1),
        (
            r#"{state="hostnotready",substate="waitingfordiscovery"}"#,
            2,
        ),
        (r#"{state="hostnotready",substate="pollingbiossetup"}"#, 1),
        (
            r#"{state="hostnotready",substate="waitingforplatformconfiguration"}"#,
            1,
        ),
        (r#"{state="hostnotready",substate="waitingforlockdown"}"#, 4),
        (r#"{state="ready",substate=""}"#, 3),
    ];

    let states_entered = env
        .test_meter
        .parsed_metrics("carbide_machines_state_entered_total");

    for expected in expected_states_entered.iter() {
        let actual = states_entered
            .iter()
            .find(|s| s.0 == expected.0)
            .unwrap_or_else(|| panic!("Did not enter state {}", expected.0));
        assert_eq!(
            actual.1.parse::<i64>().unwrap(),
            expected.1,
            "Did not enter state {} {} times",
            expected.0,
            expected.1
        );
    }

    let expected_states_exited = &[
        ("{state=\"dpunotready\",substate=\"init\"}", 1),
        (
            "{state=\"dpunotready\",substate=\"waitingfornetworkconfig\"}",
            1,
        ),
        (
            "{state=\"dpunotready\",substate=\"waitingforplatformconfiguration\"}",
            1,
        ),
        ("{state=\"hostnotready\",substate=\"discovered\"}", 1),
        (
            "{state=\"hostnotready\",substate=\"waitingfordiscovery\"}",
            2,
        ),
        ("{state=\"hostnotready\",substate=\"pollingbiossetup\"}", 1),
        (
            "{state=\"hostnotready\",substate=\"waitingforplatformconfiguration\"}",
            1,
        ),
        (
            "{state=\"hostnotready\",substate=\"waitingforlockdown\"}",
            4,
        ),
    ];

    let states_exited = env
        .test_meter
        .parsed_metrics("carbide_machines_state_exited_total");

    for expected in expected_states_exited.iter() {
        let actual = states_exited
            .iter()
            .find(|s| s.0 == expected.0)
            .unwrap_or_else(|| panic!("Did not exit state {}", expected.0));
        assert_eq!(
            actual.1.parse::<i64>().unwrap(),
            expected.1,
            "Did not exit state {} {} times",
            expected.0,
            expected.1
        );
    }
}

#[crate::sqlx_test]
async fn test_machine_creator_created_host_advances_through_dpu_discovery(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Prevent Firmware update here, since we test it in other method.
    let mut config = get_config();
    config.dpu_config.dpu_models = HashMap::new();
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        explorations_per_run: 2,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };

    let machine_creator = MachineCreator::new(
        env.pool.clone(),
        (&explorer_config).into(),
        env.api.resource_pool_registry.clone(),
        env.common_pools.clone(),
        Arc::new(env.config.rack_profiles.clone()),
        None,
        false,
        env.api.instrumentation.clone(),
    );

    // Use a known DPU serial so we can assert on the generated MachineId.
    let dpu_serial = "MT2328XZ185R".to_string();
    let expected_machine_id =
        "fm100ds3gfip02lfgleidqoitqgh8d8mdc4a3j2tdncbjrfjtvrrhn2kleg".to_string();

    let mock_dpu = DpuConfig::with_serial(dpu_serial.clone());
    let oob_mac = mock_dpu.oob_mac_address;
    let response = env
        .api
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(oob_mac, "192.0.1.1")
                .vendor_string("NVIDIA/OOB")
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    assert!(!response.address.is_empty());

    let mock_host = ManagedHostConfig::default().with_dpus(vec![mock_dpu.clone()]);
    let mut dpu_report: EndpointExplorationReport = mock_dpu.clone().into();
    dpu_report.generate_machine_id(false)?;

    assert!(dpu_report.machine_id.as_ref().is_some());
    assert_eq!(
        dpu_report.machine_id.as_ref().unwrap().to_string(),
        expected_machine_id,
    );

    let response = env
        .api
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(mock_host.bmc_mac_address, "192.0.1.1")
                .vendor_string("NVIDIA/OOB")
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();
    assert!(!response.address.is_empty());

    let interface_id = response.machine_interface_id;
    let mut ifaces = env
        .api
        .find_interfaces(tonic::Request::new(rpc::forge::InterfaceSearchQuery {
            id: Some(interface_id.unwrap()),
            ip: None,
        }))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(ifaces.interfaces.len(), 1);
    let iface = ifaces.interfaces.remove(0);
    let mut addresses = iface.address;
    let host_bmc_ip = addresses.remove(0);

    let dpu_report = Arc::new(dpu_report);
    let dpu_bmc_ip =
        discover_dpu_bmc_ip_for_machine_creator_state_test(&env, mock_dpu.bmc_mac_address).await?;
    let exploration_report = ExploredManagedHost {
        host_bmc_ip: host_bmc_ip.parse::<IpAddr>()?,
        dpus: vec![ExploredDpu {
            bmc_ip: dpu_bmc_ip,
            host_pf_mac_address: Some(mock_dpu.host_mac_address),
            host_chassis_id: None,
            report: dpu_report.clone(),
        }],
    };

    let expected_machine = ExpectedMachine {
        id: Some(uuid::Uuid::new_v4()),
        bmc_mac_address: mock_host.bmc_mac_address,
        data: ExpectedMachineData::default(),
    };

    assert!(
        machine_creator
            .create_managed_host(
                &exploration_report,
                &mut EndpointExplorationReport::default(),
                Some(&expected_machine),
                &env.pool,
            )
            .await?
    );

    let dpu_machine = db::machine::find_one(
        &env.pool,
        dpu_report.machine_id.as_ref().unwrap(),
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    let dpu_machine_id = dpu_machine.id;
    assert!(
        matches!(
            dpu_machine.current_state(),
            ManagedHostState::ConfigureAstra { .. }
        ),
        "expected ConfigureAstra, got {:?}",
        dpu_machine.current_state(),
    );
    assert_eq!(
        dpu_machine
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .machine_type,
        CpuArchitecture::Aarch64,
    );
    assert_eq!(dpu_machine.status.bmc_info.ip, Some(dpu_bmc_ip));

    assert_eq!(
        format!(
            "BF-{}",
            dpu_machine
                .status
                .bmc_info
                .firmware_version
                .as_deref()
                .unwrap()
        ),
        InitialDpuConfig::default()
            .find_bf3_entry()
            .unwrap()
            .version,
    );
    assert_eq!(
        dpu_machine
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .dmi_data
            .clone()
            .unwrap()
            .product_serial,
        dpu_serial
    );
    assert_eq!(
        dpu_machine
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .dpu_info
            .clone()
            .unwrap()
            .part_number,
        "900-9D3B6-00CV-AA0".to_string()
    );
    assert_eq!(
        dpu_machine
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .dpu_info
            .clone()
            .unwrap()
            .part_description,
        "Bluefield 3 SmartNIC Main Card".to_string()
    );

    let dpu_machine_subtype_id = DpuMachineId::try_from(dpu_machine.id).unwrap();
    let host_machine = db::machine::find_host_by_dpu_machine_id(&env.pool, &dpu_machine_subtype_id)
        .await?
        .unwrap();
    let host_machine_id = host_machine.id;
    assert!(
        matches!(
            host_machine.current_state(),
            ManagedHostState::ConfigureAstra { .. }
        ),
        "expected ConfigureAstra, got {:?}",
        host_machine.current_state(),
    );
    assert!(host_machine.status.bmc_info.ip.is_some());

    // 2nd creation does nothing.
    assert!(
        !machine_creator
            .create_managed_host(
                &exploration_report,
                &mut EndpointExplorationReport::default(),
                Some(&expected_machine),
                &env.pool,
            )
            .await?
    );

    let handler = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
        .dpu_up_threshold(chrono::Duration::minutes(1))
        .hardware_models(env.config.get_firmware_config())
        .reachability_params(env.reachability_params)
        .attestation_enabled(env.attestation_enabled)
        .dpu_enable_secure_boot(env.config.dpu_config.dpu_enable_secure_boot)
        .power_options_config(env.config.power_manager_options.clone().into())
        .build();
    env.override_machine_state_controller_handler(handler).await;

    // DpuDiscovering/Initializing -> DpuDiscovering/Configuring
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DpuDiscoveringState {
            dpu_states: model::machine::DpuDiscoveringStates {
                states: HashMap::from([
                    (dpu_machine_subtype_id, DpuDiscoveringState::Configuring,)
                ]),
            },
        }
    );

    env.run_machine_state_controller_iteration().await;

    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DpuDiscoveringState {
            dpu_states: model::machine::DpuDiscoveringStates {
                states: HashMap::from([
                    (dpu_machine_subtype_id, DpuDiscoveringState::EnableRshim,)
                ]),
            },
        }
    );

    env.run_machine_state_controller_iteration().await;

    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DpuDiscoveringState {
            dpu_states: model::machine::DpuDiscoveringStates {
                states: HashMap::from([(
                    dpu_machine_subtype_id,
                    DpuDiscoveringState::EnableSecureBoot {
                        enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
                        count: 0,
                    },
                )]),
            },
        }
    );

    env.run_machine_state_controller_iteration().await;

    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DpuDiscoveringState {
            dpu_states: model::machine::DpuDiscoveringStates {
                states: HashMap::from([(
                    dpu_machine_subtype_id,
                    DpuDiscoveringState::EnableSecureBoot {
                        enable_secure_boot_state: SetSecureBootState::SetSecureBoot,
                        count: 0,
                    },
                )]),
            },
        }
    );

    env.run_machine_state_controller_iteration().await;
    // EnableSecureBoot: RebootDPU
    env.run_machine_state_controller_iteration().await;
    // CheckSecureBootStatus:
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(
                    dpu_machine_subtype_id,
                    DpuInitState::InstallDpuOs {
                        substate: InstallDpuOsState::InstallingBFB
                    }
                )]),
            },
        }
    );

    env.run_machine_state_controller_iteration().await;
    // Wait for installComplete
    env.run_machine_state_controller_iteration().await;

    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        dpu_machine.current_state(),
        &ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(dpu_machine_subtype_id, DpuInitState::Init)]),
            },
        },
    );

    let machine_interfaces = db::machine_interface::find_by_mac_address(&env.pool, oob_mac).await?;
    assert!(!machine_interfaces.is_empty());
    let machine_interface_id = machine_interfaces[0].id;
    let topologies =
        db::machine_topology::find_by_machine_ids(&env.pool, &[dpu_machine.id]).await?;
    assert!(topologies.contains_key(&dpu_machine.id));

    let pairs =
        db::machine_topology::find_machine_bmc_pairs_by_machine_id(&env.pool, vec![dpu_machine.id])
            .await?;
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0].1, Some(dpu_bmc_ip.to_string()));

    let topology = &topologies[&dpu_machine.id][0];
    assert!(topology.topology_update_needed());

    let hardware_info = &topology.topology().discovery_data.info;
    assert!(hardware_info.block_devices.is_empty());

    let mut discovery_info = DiscoveryInfo::try_from(hardware_info.clone()).unwrap();
    discovery_info.block_devices = vec![rpc::BlockDevice {
        model: "Fake block device".to_string(),
        ..Default::default()
    }];

    let response = env
        .api
        .discover_machine(Request::new(rpc::MachineDiscoveryInfo {
            machine_interface_id: Some(machine_interface_id),
            discovery_data: Some(DiscoveryData::Info(discovery_info.clone())),
            create_machine: true,
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(response.machine_id.is_some());

    // Now let's check that DPU and host updated states and updated hardware information.
    let dpu_machine =
        db::machine::find_one(&env.pool, &dpu_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert!(dpu_machine.network_config.loopback_ip.is_some());

    let machine_interfaces = db::machine_interface::find_by_mac_address(&env.pool, oob_mac).await?;
    assert!(
        machine_interfaces[0]
            .machine_id
            .as_ref()
            .is_some_and(|id| id == &dpu_machine.id)
    );

    let host_machine =
        db::machine::find_one(&env.pool, &host_machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();

    assert_eq!(
        host_machine.current_state(),
        &ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(dpu_machine_subtype_id, DpuInitState::Init)]),
            },
        }
    );

    let topologies =
        db::machine_topology::find_by_machine_ids(&env.pool, &[dpu_machine.id]).await?;
    let topology = &topologies[&dpu_machine.id][0];
    assert!(!topology.topology_update_needed());

    let hardware_info = &topology.topology().discovery_data.info;
    assert!(!hardware_info.block_devices.is_empty());
    assert_eq!(
        hardware_info.block_devices[0].model,
        "Fake block device".to_string()
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_failed_state_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;

    db::machine::update_failure_details(
        &host,
        &mut txn,
        FailureDetails {
            cause: model::machine::FailureCause::NVMECleanFailed {
                err: "failed in module xyz.".to_string(),
            },
            failed_at: chrono::Utc::now(),
            source: model::machine::FailureSource::Scout,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // let state machine check the failure condition.
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed { .. }
    ));
}

#[crate::sqlx_test]
async fn test_nvme_clean_failed_state_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let host = mh.host().db_machine(&env.pool).await;

    let clean_failed_req = tonic::Request::new(rpc::MachineCleanupInfo {
        machine_id: Some(mh.id.into()),
        nvme: Some(
            rpc::protos::forge::machine_cleanup_info::CleanupStepResult {
                result: rpc::protos::forge::machine_cleanup_info::CleanupResult::Error as i32,
                message: "test nvme failure".to_string(),
            },
        ),
        ..Default::default()
    });

    env.api
        .cleanup_machine_completed(clean_failed_req)
        .await
        .unwrap();

    update_time_params(
        &env.pool,
        &host,
        1,
        Some(host.status.last_reboot_requested.as_ref().unwrap().time - Duration::seconds(59)),
    )
    .await;
    // let state machine check the failure condition.
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::NVMECleanFailed { .. },
                ..
            },
            retry_count: 0,
            ..
        }
    ));

    // Fail again
    let clean_failed_req = tonic::Request::new(rpc::MachineCleanupInfo {
        machine_id: Some(mh.id.into()),
        nvme: Some(
            rpc::protos::forge::machine_cleanup_info::CleanupStepResult {
                result: rpc::protos::forge::machine_cleanup_info::CleanupResult::Error as i32,
                message: "test nvme failure".to_string(),
            },
        ),
        ..Default::default()
    });
    env.api
        .cleanup_machine_completed(clean_failed_req)
        .await
        .unwrap();

    // Expire only the reboot request. Its one-minute deadline must follow the
    // real `Failed` entry so the retry does not use the state-entry fallback.
    let retry_at = Utc::now();
    assert!(host.current_version().timestamp() < retry_at);
    let reboot_request = MachineLastRebootRequested {
        time: retry_at - Duration::minutes(1),
        ..host.status.last_reboot_requested.unwrap()
    };
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(&host.id, txn.as_mut(), &reboot_request)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let retry_host = mh.host().db_machine(&env.pool).await;
    assert_eq!(retry_host.current_version(), host.current_version());
    assert_eq!(
        retry_host.status.last_reboot_requested,
        Some(reboot_request)
    );
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::NVMECleanFailed { .. },
                ..
            },
            retry_count: 1,
            ..
        }
    ));
    // Now the host cleans up successfully.
    let clean_succeeded_req = tonic::Request::new(rpc::MachineCleanupInfo {
        machine_id: Some(mh.id.into()),
        ..Default::default()
    });
    env.api
        .cleanup_machine_completed(clean_succeeded_req)
        .await
        .unwrap();

    // Run the state machine.
    env.run_machine_state_controller_iteration().await;

    // Check that we've moved the machine to the WaitingForCleanup state.
    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::WaitingForCleanup { .. }
    ));
}

#[crate::sqlx_test]
async fn test_dell_boss_initial_discovery_skips_lockdown_states(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    env.redfish_sim
        .set_boss_controller(Some(libredfish::BossController {
            id: "RAID.Slot.1".to_string(),
            drives: Some(vec![
                libredfish::model::ODataId::from("drive-1"),
                libredfish::model::ODataId::from("drive-2"),
            ]),
        }));

    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    db::machine::advance(
        &host,
        &mut txn,
        &ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::Init,
            cleanup_context: CleanupContext::InitialDiscovery,
        },
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::SecureEraseBoss {
                secure_erase_boss_context,
            },
            cleanup_context: CleanupContext::InitialDiscovery,
        } if secure_erase_boss_context.boss_controller_id == "RAID.Slot.1"
            && secure_erase_boss_context.secure_erase_jid.is_none()
            && secure_erase_boss_context.secure_erase_boss_state
                == SecureEraseBossState::SecureEraseBoss
            && secure_erase_boss_context.iteration == Some(0)
    ));

    db::machine::advance(
        &host,
        &mut txn,
        &ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::CreateBossVolume {
                create_boss_volume_context: CreateBossVolumeContext {
                    boss_controller_id: "RAID.Slot.1".to_string(),
                    create_boss_volume_jid: Some("boss-job-1".to_string()),
                    create_boss_volume_state: CreateBossVolumeState::WaitForJobCompletion,
                    iteration: Some(0),
                },
            },
            cleanup_context: CleanupContext::InitialDiscovery,
        },
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.redfish_sim
        .set_job_state_sequence(vec![libredfish::JobState::Completed]);
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        }
    ));
}

/// Checks that Init distinguishes an explicitly empty BOSS controller from an
/// unreported drive count so only the explicit empty case skips BOSS cleanup.
#[crate::sqlx_test]
async fn test_dell_boss_init_uses_reported_drive_count(pool: sqlx::PgPool) {
    enum ExpectedState {
        HostCleanup,
        SecureEraseBoss,
    }

    struct Case {
        name: &'static str,
        drives: Option<Vec<libredfish::model::ODataId>>,
        expected_state: ExpectedState,
    }

    let cases = [
        // An explicit empty drive list proves there is no BOSS media to erase.
        Case {
            name: "reported zero drives skips BOSS cleanup",
            drives: Some(Vec::new()),
            expected_state: ExpectedState::HostCleanup,
        },
        // Missing drive data is not evidence of absence, so cleanup must remain enabled.
        Case {
            name: "unreported drives preserve BOSS cleanup",
            drives: None,
            expected_state: ExpectedState::SecureEraseBoss,
        },
    ];

    let env = create_test_env(pool).await;
    let mut hosts = Vec::with_capacity(cases.len());
    for _ in &cases {
        hosts.push(create_managed_host(&env).await);
    }
    for (case, mh) in cases.into_iter().zip(hosts) {
        // Replace the environment-wide BOSS response for this row's host.
        env.redfish_sim
            .set_boss_controller(Some(libredfish::BossController {
                id: "BOSS.SL.16-1".to_string(),
                drives: case.drives,
            }));

        // Start at the shared cleanup decision and execute one controller iteration.
        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        db::machine::advance(
            &host,
            &mut txn,
            &ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::Init,
                cleanup_context: CleanupContext::InitialDiscovery,
            },
            None,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        // Reload the persisted result and apply the assertion owned by this case.
        let host = mh.host().db_machine(&env.pool).await;
        match case.expected_state {
            ExpectedState::HostCleanup => assert!(
                matches!(
                    host.current_state(),
                    ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::HostCleanup {
                            boss_controller_id: None,
                        },
                        cleanup_context: CleanupContext::InitialDiscovery,
                    }
                ),
                "{}: expected HostCleanup, got {:?}",
                case.name,
                host.current_state(),
            ),
            ExpectedState::SecureEraseBoss => assert!(
                matches!(
                    host.current_state(),
                    ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::SecureEraseBoss {
                            secure_erase_boss_context,
                        },
                        cleanup_context: CleanupContext::InitialDiscovery,
                    } if secure_erase_boss_context.boss_controller_id == "BOSS.SL.16-1"
                        && secure_erase_boss_context.secure_erase_jid.is_none()
                        && secure_erase_boss_context.secure_erase_boss_state
                            == SecureEraseBossState::SecureEraseBoss
                        && secure_erase_boss_context.iteration == Some(0)
                ),
                "{}: expected SecureEraseBoss, got {:?}",
                case.name,
                host.current_state(),
            ),
        }
    }
}

/// Checks that saved pre-job BOSS states recover empty controllers without
/// losing normal erase behavior or the cleanup context's lockdown policy.
#[crate::sqlx_test]
async fn test_dell_boss_saved_state_recovery_uses_reported_drive_count(pool: sqlx::PgPool) {
    enum ExpectedState {
        HostCleanup,
        SecureEraseBoss,
        WaitForJobCompletion,
    }

    enum ExpectedLockdown {
        NoActions,
        Exactly(Vec<libredfish::EnabledDisabled>),
        Unchecked,
    }

    struct Case {
        name: &'static str,
        saved_state: SecureEraseBossState,
        cleanup_context: CleanupContext,
        drives: Option<Vec<libredfish::model::ODataId>>,
        fail_boot_controller_read: bool,
        disable_lockdown: bool,
        starting_lockdown: libredfish::EnabledDisabled,
        expected_state: ExpectedState,
        expected_decommissioned_controller: Option<&'static str>,
        expected_lockdown: ExpectedLockdown,
    }

    let cases = [
        // Initial discovery skips an empty saved erase without storage or lockdown writes.
        Case {
            name: "saved initial-discovery erase skips an empty controller",
            saved_state: SecureEraseBossState::SecureEraseBoss,
            cleanup_context: CleanupContext::InitialDiscovery,
            drives: Some(Vec::new()),
            fail_boot_controller_read: false,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::HostCleanup,
            expected_decommissioned_controller: None,
            expected_lockdown: ExpectedLockdown::NoActions,
        },
        // Deprovision resumes after unlock, so skipping the erase must restore lockdown.
        Case {
            name: "saved deprovision erase restores lockdown when skipping",
            saved_state: SecureEraseBossState::SecureEraseBoss,
            cleanup_context: CleanupContext::Deprovision,
            drives: Some(Vec::new()),
            fail_boot_controller_read: false,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::HostCleanup,
            expected_decommissioned_controller: None,
            expected_lockdown: ExpectedLockdown::Exactly(vec![
                libredfish::EnabledDisabled::Enabled,
            ]),
        },
        // A saved pre-unlock state must skip before issuing the obsolete disable command.
        Case {
            name: "saved unlock skips before disabling lockdown",
            saved_state: SecureEraseBossState::UnlockHost,
            cleanup_context: CleanupContext::Deprovision,
            drives: Some(Vec::new()),
            fail_boot_controller_read: false,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::HostCleanup,
            expected_decommissioned_controller: None,
            expected_lockdown: ExpectedLockdown::Exactly(vec![
                libredfish::EnabledDisabled::Enabled,
            ]),
        },
        // Reported drives keep the original erase request and job-waiting transition.
        Case {
            name: "saved erase with drives requests decommissioning",
            saved_state: SecureEraseBossState::SecureEraseBoss,
            cleanup_context: CleanupContext::InitialDiscovery,
            drives: Some(vec![
                libredfish::model::ODataId::from("drive-1"),
                libredfish::model::ODataId::from("drive-2"),
            ]),
            fail_boot_controller_read: false,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::WaitForJobCompletion,
            expected_decommissioned_controller: Some("BOSS.SL.16-1"),
            expected_lockdown: ExpectedLockdown::Unchecked,
        },
        // The lifecycle profile overrides the normal deprovision relock policy.
        Case {
            name: "saved deprovision erase honors disabled lockdown",
            saved_state: SecureEraseBossState::SecureEraseBoss,
            cleanup_context: CleanupContext::Deprovision,
            drives: Some(Vec::new()),
            fail_boot_controller_read: false,
            disable_lockdown: true,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::HostCleanup,
            expected_decommissioned_controller: None,
            expected_lockdown: ExpectedLockdown::NoActions,
        },
        // A transient rediscovery failure must not block erase with the saved controller ID.
        Case {
            name: "saved erase continues after controller rediscovery fails",
            saved_state: SecureEraseBossState::SecureEraseBoss,
            cleanup_context: CleanupContext::Deprovision,
            drives: Some(vec![
                libredfish::model::ODataId::from("drive-1"),
                libredfish::model::ODataId::from("drive-2"),
            ]),
            fail_boot_controller_read: true,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Disabled,
            expected_state: ExpectedState::WaitForJobCompletion,
            expected_decommissioned_controller: Some("BOSS.SL.16-1"),
            expected_lockdown: ExpectedLockdown::NoActions,
        },
        // A transient read failure before UnlockHost must preserve the saved unlock transition.
        Case {
            name: "saved unlock continues after controller rediscovery fails",
            saved_state: SecureEraseBossState::UnlockHost,
            cleanup_context: CleanupContext::Deprovision,
            drives: Some(vec![
                libredfish::model::ODataId::from("drive-1"),
                libredfish::model::ODataId::from("drive-2"),
            ]),
            fail_boot_controller_read: true,
            disable_lockdown: false,
            starting_lockdown: libredfish::EnabledDisabled::Enabled,
            expected_state: ExpectedState::SecureEraseBoss,
            expected_decommissioned_controller: None,
            expected_lockdown: ExpectedLockdown::Exactly(vec![
                libredfish::EnabledDisabled::Disabled,
            ]),
        },
    ];

    let env = create_test_env(pool).await;
    let normal_host = create_managed_host(&env).await;
    let mut expected_machine_data = ExpectedMachineData::default();
    expected_machine_data
        .host_lifecycle_profile
        .disable_lockdown = Some(true);
    let lockdown_disabled_host = create_managed_host_with_config(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(expected_machine_data),
    )
    .await;

    for case in cases {
        let (mh, inactive_host) = if case.disable_lockdown {
            (&lockdown_disabled_host, &normal_host)
        } else {
            (&normal_host, &lockdown_disabled_host)
        };

        // Reset the environment-wide simulator inputs for this row's host.
        env.redfish_sim
            .set_boss_controller(Some(libredfish::BossController {
                id: "BOSS.SL.16-1".to_string(),
                drives: case.drives,
            }));
        if case.fail_boot_controller_read {
            env.redfish_sim.fail_next_boss_controller_read(
                libredfish::RedfishError::GenericError {
                    error: "transient boss controller read failure".to_string(),
                },
            );
        }
        env.redfish_sim.set_lockdown(case.starting_lockdown);
        let redfish_checkpoint = env.redfish_sim.timepoint();
        let platform_action_count = env.redfish_sim.platform_actions().len();
        let bmc_host = mh
            .host()
            .db_machine(&env.pool)
            .await
            .status
            .bmc_info
            .ip
            .expect("managed-host fixture must have a BMC address")
            .to_string();

        // Resume the saved pre-job state and execute exactly one controller iteration.
        set_host_controller_state_stuck_in(
            &env,
            mh.host().id,
            &ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::SecureEraseBoss {
                    secure_erase_boss_context: SecureEraseBossContext {
                        boss_controller_id: "BOSS.SL.16-1".to_string(),
                        secure_erase_jid: None,
                        secure_erase_boss_state: case.saved_state,
                        iteration: Some(0),
                    },
                },
                cleanup_context: case.cleanup_context,
            },
            0,
        )
        .await;
        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        assert_eq!(
            db::machine::lookup_managed_host_state(&env.pool, inactive_host.id.into())
                .await
                .unwrap(),
            Some(ManagedHostState::Ready),
            "{}: inactive host must stay out of cleanup",
            case.name,
        );

        // Reload the persisted branch result before checking its external effects.
        let host = mh.host().db_machine(&env.pool).await;
        match case.expected_state {
            ExpectedState::HostCleanup => assert!(
                matches!(
                    host.current_state(),
                    ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::HostCleanup {
                            boss_controller_id: None,
                        },
                        cleanup_context,
                    } if *cleanup_context == case.cleanup_context
                ),
                "{}: expected HostCleanup, got {:?}",
                case.name,
                host.current_state(),
            ),
            ExpectedState::SecureEraseBoss => assert!(
                matches!(
                    host.current_state(),
                    ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::SecureEraseBoss {
                            secure_erase_boss_context: SecureEraseBossContext {
                                boss_controller_id,
                                secure_erase_jid: None,
                                secure_erase_boss_state: SecureEraseBossState::SecureEraseBoss,
                                iteration: Some(0),
                            },
                        },
                        cleanup_context,
                    } if boss_controller_id == "BOSS.SL.16-1"
                        && *cleanup_context == case.cleanup_context
                ),
                "{}: expected SecureEraseBoss, got {:?}",
                case.name,
                host.current_state(),
            ),
            ExpectedState::WaitForJobCompletion => assert!(
                matches!(
                    host.current_state(),
                    ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::SecureEraseBoss {
                            secure_erase_boss_context: SecureEraseBossContext {
                                boss_controller_id,
                                secure_erase_jid: None,
                                secure_erase_boss_state:
                                    SecureEraseBossState::WaitForJobCompletion,
                                iteration: Some(0),
                            },
                        },
                        cleanup_context,
                    } if boss_controller_id == "BOSS.SL.16-1"
                        && *cleanup_context == case.cleanup_context
                ),
                "{}: expected WaitForJobCompletion, got {:?}",
                case.name,
                host.current_state(),
            ),
        }

        let decommissioned: Vec<_> = env
            .redfish_sim
            .actions_since(&redfish_checkpoint)
            .for_host(&bmc_host)
            .into_iter()
            .filter_map(|action| match action {
                RedfishSimAction::DecommissionStorageController { controller_id } => {
                    Some(controller_id)
                }
                _ => None,
            })
            .collect();
        match case.expected_decommissioned_controller {
            Some(controller_id) => assert_eq!(
                decommissioned,
                vec![controller_id],
                "{}: unexpected BOSS decommission requests",
                case.name,
            ),
            None => assert!(
                decommissioned.is_empty(),
                "{}: zero-drive recovery must not request BOSS decommissioning; got {decommissioned:?}",
                case.name,
            ),
        }

        let lockdown_actions: Vec<_> = env.redfish_sim.platform_actions()[platform_action_count..]
            .iter()
            .filter_map(|action| match action {
                RedfishSimPlatformAction::SetIdracLockdown { host, enabled }
                    if host == &bmc_host =>
                {
                    Some(*enabled)
                }
                _ => None,
            })
            .collect();
        match case.expected_lockdown {
            ExpectedLockdown::NoActions => assert!(
                lockdown_actions.is_empty(),
                "{}: expected no lockdown commands, got {lockdown_actions:?}",
                case.name,
            ),
            ExpectedLockdown::Exactly(expected) => assert_eq!(
                lockdown_actions, expected,
                "{}: unexpected lockdown commands",
                case.name,
            ),
            ExpectedLockdown::Unchecked => {}
        }

        // Each pass visits both hosts. Reset this host's controller state to `Ready`
        // so later cases do not run its leftover cleanup.
        set_host_controller_state_stuck_in(&env, mh.host().id, &ManagedHostState::Ready, 0).await;
    }
}

#[crate::sqlx_test]
async fn test_dell_boss_deprovision_lockhost_honors_disable_lockdown(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    for disable_lockdown in [false, true] {
        let mut expected_machine_data = ExpectedMachineData::default();
        expected_machine_data
            .host_lifecycle_profile
            .disable_lockdown = Some(disable_lockdown);
        let mh = create_managed_host_with_config(
            &env,
            ManagedHostConfig::default().with_expected_machine_data(expected_machine_data),
        )
        .await;

        // BOSS cleanup unlocks the host before reaching LockHost.
        env.redfish_sim
            .set_lockdown(libredfish::EnabledDisabled::Disabled);
        let platform_action_count = env.redfish_sim.platform_actions().len();
        let enabled_lockdown_count = env
            .redfish_sim
            .lockdown_states()
            .into_iter()
            .filter(|state| *state == libredfish::EnabledDisabled::Enabled)
            .count();

        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        db::machine::advance(
            &host,
            &mut txn,
            &ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::CreateBossVolume {
                    create_boss_volume_context: CreateBossVolumeContext {
                        boss_controller_id: "RAID.Slot.1".to_string(),
                        create_boss_volume_jid: None,
                        create_boss_volume_state: CreateBossVolumeState::LockHost,
                        iteration: Some(0),
                    },
                },
                cleanup_context: CleanupContext::Deprovision,
            },
            None,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        // Observe LockHost's immediate successor before another host's pending
        // work allows this host to be requeued and advance again.
        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        let platform_actions = env.redfish_sim.platform_actions();
        let lockdown_actions: Vec<_> = platform_actions[platform_action_count..]
            .iter()
            .filter_map(|action| match action {
                RedfishSimPlatformAction::SetIdracLockdown { enabled, .. } => Some(*enabled),
                _ => None,
            })
            .collect();
        assert_eq!(
            lockdown_actions,
            if disable_lockdown {
                Vec::new()
            } else {
                vec![libredfish::EnabledDisabled::Enabled]
            },
            "Redfish lockdown operation should follow disable_lockdown={disable_lockdown}",
        );

        let enabled_lockdown_count_after = env
            .redfish_sim
            .lockdown_states()
            .into_iter()
            .filter(|state| *state == libredfish::EnabledDisabled::Enabled)
            .count();
        assert_eq!(
            enabled_lockdown_count_after,
            enabled_lockdown_count + usize::from(!disable_lockdown),
            "simulated BMC lockdown state should follow the host policy",
        );

        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::BomValidating {
                    bom_validating_state: BomValidating::UpdatingInventory(BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Cleanup),
                        ..
                    }),
                }
            ),
            "LockHost should advance to cleanup inventory validation after applying the lockdown policy",
        );
    }
}

/// The BOSS volume job's scheduling check reboots for a scheduled job, skips
/// the reboot for a completed one, and enters failure handling for a failed
/// one, keeping the volume context.
#[crate::sqlx_test]
async fn test_dell_boss_volume_job_scheduling_follows_job_state(pool: sqlx::PgPool) {
    const JOB_ID: &str = "JID_BOSS_VOLUME";

    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    struct Case {
        job_state: Result<libredfish::JobState, http::StatusCode>,
        expected_jid: Option<&'static str>,
        expected_state: fn(&CreateBossVolumeState) -> bool,
    }
    let enters_recovery = |state: &CreateBossVolumeState| {
        matches!(
            state,
            CreateBossVolumeState::HandleJobFailure {
                power_state: PowerState::Off,
                ..
            }
        )
    };
    let cases = [
        Case {
            job_state: Ok(libredfish::JobState::Scheduled),
            expected_jid: Some(JOB_ID),
            expected_state: |state| matches!(state, CreateBossVolumeState::RebootHost),
        },
        Case {
            job_state: Ok(libredfish::JobState::Completed),
            expected_jid: Some(JOB_ID),
            expected_state: |state| matches!(state, CreateBossVolumeState::WaitForJobCompletion),
        },
        Case {
            job_state: Ok(libredfish::JobState::Failed),
            expected_jid: None,
            expected_state: enters_recovery,
        },
        Case {
            job_state: Err(http::StatusCode::NOT_FOUND),
            expected_jid: None,
            expected_state: enters_recovery,
        },
    ];
    for Case {
        job_state,
        expected_jid,
        expected_state,
    } in cases
    {
        match &job_state {
            Ok(state) => env.redfish_sim.set_job_state_sequence(vec![state.clone()]),
            Err(status) => env
                .redfish_sim
                .fail_next_job_state_read(boss_http_error(*status)),
        }
        // Past the five-minute grace period, at the last iteration that can recover.
        set_host_controller_state_stuck_in(
            &env,
            mh.host().id,
            &ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::CreateBossVolume {
                    create_boss_volume_context: CreateBossVolumeContext {
                        boss_controller_id: "RAID.Slot.1".to_string(),
                        create_boss_volume_jid: Some(JOB_ID.to_string()),
                        create_boss_volume_state: CreateBossVolumeState::WaitForJobScheduled,
                        iteration: Some(3),
                    },
                },
                cleanup_context: CleanupContext::Deprovision,
            },
            10,
        )
        .await;

        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        let ManagedHostState::WaitingForCleanup {
            cleanup_state:
                CleanupState::CreateBossVolume {
                    create_boss_volume_context: context,
                },
            cleanup_context: CleanupContext::Deprovision,
        } = host.current_state()
        else {
            panic!(
                "{job_state:?}: expected CreateBossVolume cleanup, got {:?}",
                host.current_state()
            );
        };
        assert_eq!(context.boss_controller_id, "RAID.Slot.1", "{job_state:?}");
        assert_eq!(context.iteration, Some(3), "{job_state:?}");
        assert_eq!(
            context.create_boss_volume_jid.as_deref(),
            expected_jid,
            "{job_state:?}"
        );
        assert!(
            expected_state(&context.create_boss_volume_state),
            "{job_state:?}: unexpected {:?}",
            context.create_boss_volume_state
        );
    }
}

/// Checks that submission errors never spend the budget reserved for job polling.
#[crate::sqlx_test]
async fn test_dell_boss_submit_failure_preserves_state(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let bmc_host = mh
        .host()
        .db_machine(&env.pool)
        .await
        .status
        .bmc_info
        .ip
        .unwrap()
        .to_string();
    env.redfish_sim
        .set_boss_controller(Some(libredfish::BossController {
            id: BOSS_RETRY_CONTROLLER.to_string(),
            drives: None,
        }));

    for erase in [true, false] {
        let operation = if erase {
            "decommission_controller"
        } else {
            "create_volume"
        };
        for iteration in [
            // Even with recovery left and the grace period elapsed, rejected writes do not recover.
            3, // Exhaustion does not turn a rejected write into a successful wait.
            4,
        ] {
            let start = boss_retry_state(erase, iteration, None, false);
            set_host_controller_state_stuck_in(&env, mh.id, &start, 10).await;
            let before = mh.host().db_machine(&env.pool).await;
            let checkpoint = env.redfish_sim.timepoint();
            let reads_before = env.redfish_sim.resource_requests().len();
            let creates_before = env.redfish_sim.boss_create_requests(&bmc_host).len();
            let rejected = || Err(boss_http_error(http::StatusCode::INTERNAL_SERVER_ERROR));
            script_boss_submit(&env.redfish_sim, &bmc_host, erase, [rejected(), rejected()]);

            // An error leaves the machine eligible to try the same write on the next pass.
            for count in [1, 2] {
                env.run_machine_state_controller_iteration_no_requeue()
                    .await;
                let host = mh.host().db_machine(&env.pool).await;
                assert_eq!(host.current_state(), &start);
                assert_eq!(host.current_version(), before.current_version());
                assert!(
                    matches!(&host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Error { err, .. })
                        if err.contains(operation) && err.contains("HTTP status 500")),
                    "{:?}",
                    host.controller_state_outcome,
                );
                let actions = env
                    .redfish_sim
                    .actions_since(&checkpoint)
                    .for_host(&bmc_host);
                assert_boss_submissions(
                    &env.redfish_sim,
                    &bmc_host,
                    erase,
                    creates_before,
                    &actions,
                    count,
                );
                // Submission does not read volume inventory.
                assert_eq!(env.redfish_sim.resource_requests().len(), reads_before);
            }
        }
    }
}

const BOSS_RETRY_CONTROLLER: &str = "BOSS.1";
const BOSS_RETRY_JOB: &str = "JID_boss_retry";

/// Builds a persisted BOSS state without executing the earlier cleanup steps.
fn boss_retry_state(
    erase: bool,
    iteration: u32,
    job: Option<&str>,
    completion: bool,
) -> ManagedHostState {
    let cleanup_state = if erase {
        CleanupState::SecureEraseBoss {
            secure_erase_boss_context: SecureEraseBossContext {
                boss_controller_id: BOSS_RETRY_CONTROLLER.to_string(),
                secure_erase_jid: job.map(str::to_string),
                iteration: Some(iteration),
                secure_erase_boss_state: if completion {
                    SecureEraseBossState::WaitForJobCompletion
                } else {
                    SecureEraseBossState::SecureEraseBoss
                },
            },
        }
    } else {
        CleanupState::CreateBossVolume {
            create_boss_volume_context: CreateBossVolumeContext {
                boss_controller_id: BOSS_RETRY_CONTROLLER.to_string(),
                create_boss_volume_jid: job.map(str::to_string),
                iteration: Some(iteration),
                create_boss_volume_state: if completion {
                    CreateBossVolumeState::WaitForJobCompletion
                } else if job.is_some() {
                    CreateBossVolumeState::WaitForJobScheduled
                } else {
                    CreateBossVolumeState::CreateBossVolume
                },
            },
        }
    };
    ManagedHostState::WaitingForCleanup {
        cleanup_context: CleanupContext::Deprovision,
        cleanup_state,
    }
}

/// Supplies a typed HTTP error through the same conversion as a legacy BMC response.
fn boss_http_error(status_code: http::StatusCode) -> libredfish::RedfishError {
    libredfish::RedfishError::HTTPErrorCode {
        url: "/redfish/v1/boss-test".to_string(),
        status_code,
        response_body: "BOSS test response".to_string(),
    }
}

/// Scripts only the selected write so a wrong dispatch cannot consume the result.
fn script_boss_submit(
    sim: &RedfishSim,
    host: &str,
    erase: bool,
    results: impl IntoIterator<Item = Result<Option<String>, libredfish::RedfishError>>,
) {
    if erase {
        sim.script_boss_decommission(host, results);
    } else {
        sim.script_boss_create(host, results);
    }
}

/// Verifies the exact writes and rejects any unrelated power or reset actions.
fn assert_boss_submissions(
    sim: &RedfishSim,
    host: &str,
    erase: bool,
    creates_before: usize,
    actions: &[RedfishSimAction],
    count: usize,
) {
    assert_eq!(actions.len(), if erase { count } else { 0 }, "{actions:?}");
    assert!(actions.iter().all(|action| {
        matches!(action, RedfishSimAction::DecommissionStorageController { controller_id } if controller_id == BOSS_RETRY_CONTROLLER)
    }), "{actions:?}");
    assert_eq!(
        sim.boss_create_requests(host)[creates_before..],
        vec![
            (BOSS_RETRY_CONTROLLER.to_string(), "VD_0".to_string());
            if erase { 0 } else { count }
        ],
    );
}

/// Checks persisted job release, wait, and error outcomes when recovery is exhausted.
#[crate::sqlx_test]
async fn test_dell_boss_exhausted_job_failure(pool: sqlx::PgPool) {
    enum Poll {
        ConnectError,
        StatusError(http::StatusCode),
        Job(libredfish::JobState),
    }

    const CONNECT_ERROR: &str = "test BMC connection failed";
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let bmc_host = mh
        .host()
        .db_machine(&env.pool)
        .await
        .status
        .bmc_info
        .ip
        .unwrap()
        .to_string();
    for (erase, completion, waiting_for) in [
        (true, true, "to complete"),
        (false, false, "to be scheduled"),
        (false, true, "to complete"),
    ] {
        let start = boss_retry_state(erase, 4, Some(BOSS_RETRY_JOB), completion);
        for (name, response, age_minutes, retained_reason) in [
            // Failure before a status read reports the underlying connection error only.
            (
                "connection failed",
                Poll::ConnectError,
                10,
                Some((CONNECT_ERROR, false)),
            ),
            // A service error proves nothing about the existing job.
            (
                "lookup unavailable",
                Poll::StatusError(http::StatusCode::SERVICE_UNAVAILABLE),
                10,
                Some(("HTTP status 503", true)),
            ),
            // Polling a new job must not hide exhaustion, even while the job is running.
            (
                "job running",
                Poll::Job(libredfish::JobState::Running),
                10,
                Some((waiting_for, true)),
            ),
            // A job can be temporarily invisible during grace, even with no budget left.
            (
                "job missing during grace",
                Poll::StatusError(http::StatusCode::NOT_FOUND),
                0,
                Some(("HTTP status 404", false)),
            ),
            // A reported failure allows resubmission.
            (
                "job failed",
                Poll::Job(libredfish::JobState::Failed),
                10,
                None,
            ),
            // A missing job after the grace period also allows resubmission.
            (
                "job missing",
                Poll::StatusError(http::StatusCode::NOT_FOUND),
                10,
                None,
            ),
        ] {
            set_host_controller_state_stuck_in(&env, mh.id, &start, age_minutes).await;
            let before = mh.host().db_machine(&env.pool).await;
            let checkpoint = env.redfish_sim.timepoint();
            let creates_before = env.redfish_sim.boss_create_requests(&bmc_host).len();
            let expects_wait = matches!(response, Poll::Job(libredfish::JobState::Running));
            match response {
                Poll::ConnectError => env.redfish_sim.set_create_client_error(CONNECT_ERROR),
                Poll::Job(state) => env.redfish_sim.set_job_state_sequence(vec![state]),
                Poll::StatusError(status) => env
                    .redfish_sim
                    .fail_next_job_state_read(boss_http_error(status)),
            }

            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            env.redfish_sim.clear_create_client_error();
            let host = mh.host().db_machine(&env.pool).await;
            let actions = env
                .redfish_sim
                .actions_since(&checkpoint)
                .for_host(&bmc_host);
            assert_boss_submissions(
                &env.redfish_sim,
                &bmc_host,
                erase,
                creates_before,
                &actions,
                0,
            );
            if let Some((detail, shows_exhaustion)) = retained_reason {
                assert_eq!(host.current_state(), &start, "{name}");
                assert_eq!(host.current_version(), before.current_version(), "{name}");
                assert!(
                    matches!(&host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Error { err, .. })
                        if err.contains(detail)
                            && err.contains("handler outcome: Wait(") == expects_wait
                            && err.contains("recovery attempts used up (4 completed); manual intervention needed") == shows_exhaustion),
                    "{name}: {:?}",
                    host.controller_state_outcome,
                );
                continue;
            }

            assert_eq!(
                host.current_state(),
                &boss_retry_state(erase, 4, None, false),
                "{name}"
            );
            // A later iteration writes once and saves the new job ID without another recovery.
            const NEW_JOB: &str = "JID_boss_resubmitted";
            script_boss_submit(
                &env.redfish_sim,
                &bmc_host,
                erase,
                [Ok(Some(NEW_JOB.to_string()))],
            );
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let host = mh.host().db_machine(&env.pool).await;
            assert_eq!(
                host.current_state(),
                &boss_retry_state(erase, 4, Some(NEW_JOB), erase),
                "{name}"
            );
            let actions = env
                .redfish_sim
                .actions_since(&checkpoint)
                .for_host(&bmc_host);
            assert_boss_submissions(
                &env.redfish_sim,
                &bmc_host,
                erase,
                creates_before,
                &actions,
                1,
            );
        }
    }

    // A successful response without a vendor job ID still enters polling.
    for erase in [true, false] {
        let start = boss_retry_state(erase, 4, None, false);
        set_host_controller_state_stuck_in(&env, mh.id, &start, 10).await;
        let checkpoint = env.redfish_sim.timepoint();
        let creates_before = env.redfish_sim.boss_create_requests(&bmc_host).len();
        script_boss_submit(&env.redfish_sim, &bmc_host, erase, [Ok(None)]);
        env.run_machine_state_controller_iteration_no_requeue()
            .await;
        let polling = mh.host().db_machine(&env.pool).await;
        let expected = if erase {
            boss_retry_state(true, 4, None, true)
        } else {
            ManagedHostState::WaitingForCleanup {
                cleanup_context: CleanupContext::Deprovision,
                cleanup_state: CleanupState::CreateBossVolume {
                    create_boss_volume_context: CreateBossVolumeContext {
                        boss_controller_id: BOSS_RETRY_CONTROLLER.to_string(),
                        create_boss_volume_jid: None,
                        iteration: Some(4),
                        create_boss_volume_state: CreateBossVolumeState::WaitForJobScheduled,
                    },
                },
            }
        };
        assert_eq!(polling.current_state(), &expected);

        // The missing ID is diagnosed without resending the write.
        env.run_machine_state_controller_iteration_no_requeue()
            .await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &expected);
        assert_eq!(host.current_version(), polling.current_version());
        let missing_job_error = if erase {
            "failed to advance state: could not find job ID in the state's context"
        } else {
            "failed to advance state: could not find job ID in the create BOSS volume context"
        };
        assert!(
            matches!(&host.controller_state_outcome, Some(PersistentStateHandlerOutcome::Error { err, .. })
                if err == missing_job_error),
            "{:?}",
            host.controller_state_outcome,
        );
        let actions = env
            .redfish_sim
            .actions_since(&checkpoint)
            .for_host(&bmc_host);
        assert_boss_submissions(
            &env.redfish_sim,
            &bmc_host,
            erase,
            creates_before,
            &actions,
            1,
        );
    }
}

#[crate::sqlx_test]
async fn test_repeated_initial_discovery_cleanup_failure_preserves_host_init_source(
    pool: sqlx::PgPool,
) {
    fn cleanup_failed_request(machine_id: MachineId) -> Request<rpc::MachineCleanupInfo> {
        Request::new(rpc::MachineCleanupInfo {
            machine_id: machine_id.into(),
            nvme: Some(
                rpc::protos::forge::machine_cleanup_info::CleanupStepResult {
                    result: rpc::protos::forge::machine_cleanup_info::CleanupResult::Error as i32,
                    message: "test nvme failure".to_string(),
                },
            ),
            ..Default::default()
        })
    }

    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let waiting_for_initial_discovery_cleanup = ManagedHostState::WaitingForCleanup {
        cleanup_state: CleanupState::HostCleanup {
            boss_controller_id: None,
        },
        cleanup_context: CleanupContext::InitialDiscovery,
    };

    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    db::machine::advance(
        &host,
        &mut txn,
        &waiting_for_initial_discovery_cleanup,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.api
        .cleanup_machine_completed(cleanup_failed_request(mh.id.into()))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::NVMECleanFailed { .. },
                source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        host.status.failure_details.source,
        FailureSource::StateMachineArea(StateMachineArea::HostInit)
    ));
    let first_failed_at = host.status.failure_details.failed_at;

    tokio::time::sleep(std::time::Duration::from_millis(1)).await;

    env.api
        .cleanup_machine_completed(cleanup_failed_request(mh.id.into()))
        .await
        .unwrap();

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.status.failure_details.source,
        FailureSource::StateMachineArea(StateMachineArea::HostInit)
    ));
    assert!(
        host.status.failure_details.failed_at > first_failed_at,
        "repeated cleanup failure should refresh failure details"
    );

    env.api
        .cleanup_machine_completed(Request::new(rpc::MachineCleanupInfo {
            machine_id: Some(mh.id.into()),
            ..Default::default()
        }))
        .await
        .unwrap();

    // Make the recovery timestamp unambiguously newer than the failed state version and failed_at.
    let mut txn = env.db_txn().await;
    db::machine::set_cleanup_time(&mh.id, chrono::Utc::now() + Duration::seconds(1), &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery
        }
    ));
}

#[crate::sqlx_test]
async fn test_hdd_clean_failed_state_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let host = mh.host().db_machine(&env.pool).await;

    let clean_failed_req = tonic::Request::new(rpc::MachineCleanupInfo {
        machine_id: Some(mh.id.into()),
        hdd: Some(
            rpc::protos::forge::machine_cleanup_info::CleanupStepResult {
                result: rpc::protos::forge::machine_cleanup_info::CleanupResult::Error as i32,
                message: "test hdd failure".to_string(),
            },
        ),
        ..Default::default()
    });

    env.api
        .cleanup_machine_completed(clean_failed_req)
        .await
        .unwrap();

    update_time_params(
        &env.pool,
        &host,
        1,
        Some(host.status.last_reboot_requested.as_ref().unwrap().time - Duration::seconds(59)),
    )
    .await;
    // let state machine check the failure condition.
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::NVMECleanFailed { .. },
                ..
            },
            retry_count: 0,
            ..
        }
    ));
}

/// If the DPU stops sending us health updates we eventually mark it unhealthy
#[crate::sqlx_test]
async fn test_dpu_heartbeat(pool: sqlx::PgPool) -> sqlx::Result<()> {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // Ensure DPU network status is recorded
    mh.network_configured(&env).await;

    // Use one nondefault deadline for both healthy and expired heartbeats.
    let dpu_up_threshold = Duration::minutes(2);
    let handler = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
        .dpu_up_threshold(dpu_up_threshold)
        .reachability_params(env.reachability_params)
        .attestation_enabled(env.attestation_enabled)
        .hardware_models(env.config.get_firmware_config())
        .power_options_config(env.config.power_manager_options.clone().into())
        .build();
    env.override_machine_state_controller_handler(handler).await;
    env.run_machine_state_controller_iteration().await;

    let dpu_machine = mh.dpu().db_machine(&env.pool).await;
    assert!(
        dpu_machine
            .dpu_agent_health_report()
            .unwrap()
            .alerts
            .is_empty()
    );

    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpus_up_count{fresh=\"true\"}")
            .unwrap(),
        "1"
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpus_healthy_count{fresh=\"true\"}")
            .unwrap(),
        r#"1"#
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpu_health_check_failed_count"),
        None
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_unhealthy_by_probe_id_count{fresh=\"true\",in_use=\"false\",probe_id=\"HeartbeatTimeout\",probe_target=\"forge-dpu-agent\"}"),
        None,
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_unhealthy_by_probe_id_count{fresh=\"true\",in_use=\"false\",probe_id=\"HeartbeatTimeout\",probe_target=\"hardware-health\"}"),
        None,
    );

    // `update_network_status_observation` rejects older reports, so backdate
    // the stored fixture directly. Two and a half minutes exceeds the override
    // but not the five-minute default. Keep health fresh and the timestamp gap
    // below the override so only the network heartbeat's age triggers timeout.
    let now = Utc::now();
    let stale_observed_at = now - Duration::seconds(150);
    let health_observed_at = now - Duration::minutes(1);
    let mut txn = env.db_txn().await;
    let updated = sqlx::query(
        "UPDATE machines \
         SET network_status_observation = \
             jsonb_set(network_status_observation, '{observed_at}', $2), \
             health_reports = \
             jsonb_set(health_reports, '{merges,forge-dpu-agent,observed_at}', $3) \
         WHERE id = $1",
    )
    .bind(dpu_machine.id)
    .bind(sqlx::types::Json(stale_observed_at))
    .bind(sqlx::types::Json(health_observed_at))
    .execute(txn.as_mut())
    .await?;
    assert_eq!(updated.rows_affected(), 1);
    txn.commit().await.expect("commit the stale heartbeat");

    let dpu_machine = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu_machine
            .network_status_observation
            .as_ref()
            .expect("DPU should have reported network status")
            .observed_at,
        stale_observed_at,
    );
    assert_eq!(
        dpu_machine.dpu_agent_health_report().unwrap().observed_at,
        Some(health_observed_at),
    );

    let host_before_timeout = mh.host().db_machine(&env.pool).await;

    // The first iteration persists the timeout.
    env.run_machine_state_controller_iteration().await;

    let dpu_machine = mh.dpu().db_machine(&env.pool).await;
    let report = dpu_machine.dpu_agent_health_report().unwrap();
    assert_eq!(
        report.alerts.len(),
        1,
        "expected a persisted heartbeat timeout"
    );
    let alert = &report.alerts[0];
    assert_eq!(alert.id, HealthProbeId::heartbeat_timeout());
    assert_eq!(
        alert.target.as_deref(),
        Some(HealthReport::DPU_AGENT_SOURCE)
    );
    assert_eq!(
        alert.message,
        format!("Last seen over {dpu_up_threshold} ago"),
    );

    let host_after_timeout = mh.host().db_machine(&env.pool).await;
    assert_eq!(host_after_timeout.current_state(), &ManagedHostState::Ready);
    assert_eq!(
        host_after_timeout.current_version(),
        host_before_timeout.current_version(),
    );
    let Some(PersistentStateHandlerOutcome::DoNothing {
        source_ref: Some(timeout_source),
    }) = &host_after_timeout.controller_state_outcome
    else {
        panic!("expected a committed heartbeat timeout iteration");
    };

    // The second iteration collects metrics from the persisted timeout.
    env.run_machine_state_controller_iteration().await;

    let dpu_after_metrics = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(dpu_after_metrics.dpu_agent_health_report(), Some(report));

    // The up count reflects the heartbeat timeout.
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpus_up_count{fresh=\"true\"}")
            .unwrap(),
        "0"
    );
    // The report now says heartbeat timeout, which is unhealthy.
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpus_healthy_count{fresh=\"true\"}")
            .unwrap(),
        "0"
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpu_health_check_failed_count{failure=\"HeartbeatTimeout [Target: forge-dpu-agent]\",fresh=\"true\",probe_id=\"HeartbeatTimeout\",probe_target=\"forge-dpu-agent\"}")
            .unwrap(),
        "1"
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_unhealthy_by_probe_id_count{fresh=\"true\",in_use=\"false\",probe_id=\"HeartbeatTimeout\",probe_target=\"forge-dpu-agent\"}")
            .unwrap(),
        "1",
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_unhealthy_by_probe_id_count{fresh=\"true\",in_use=\"false\",probe_id=\"HeartbeatTimeout\",probe_target=\"hardware-health\"}"),
        None,
    );
    assert_eq!(
        env.test_meter
            .formatted_metric(
                "carbide_hosts_health_status_count{fresh=\"true\",healthy=\"false\",in_use=\"false\"}"
            )
            .unwrap(),
        "1"
    );

    let host_after_metrics = mh.host().db_machine(&env.pool).await;
    assert_eq!(host_after_metrics.current_state(), &ManagedHostState::Ready);
    assert_eq!(
        host_after_metrics.current_version(),
        host_before_timeout.current_version(),
    );
    let Some(PersistentStateHandlerOutcome::DoNothing {
        source_ref: Some(metrics_source),
    }) = &host_after_metrics.controller_state_outcome
    else {
        panic!("expected a committed metrics iteration");
    };
    assert_ne!(metrics_source, timeout_source);

    Ok(())
}

#[crate::sqlx_test]
async fn test_failed_state_host_discovery_recovery(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;

    db::machine::update_failure_details(
        &host,
        &mut txn,
        FailureDetails {
            cause: model::machine::FailureCause::Discovery {
                err: "host discovery failed".to_string(),
            },
            failed_at: chrono::Utc::now(),
            source: model::machine::FailureSource::Scout,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // let state machine check the failure condition.

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed { retry_count: 0, .. }
    ));

    update_time_params(&env.pool, &host, 1, None).await;
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed { retry_count: 1, .. }
    ));

    let pxe = env
        .api
        .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
            arch: rpc::forge::MachineArchitecture::X86 as i32,
            product: None,
            client_ip: Some(host.status.interfaces[0].addresses[0].to_string()),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();

    assert!(pxe.pxe_script.contains("scout.efi"));

    let response = forge_agent_control(&env, mh.id).await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(response.legacy_action, LegacyAction::Discovery as i32);

    discovery_completed(&env, &mh.id).await;

    env.run_machine_state_controller_iteration().await;
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_reboot_attempts_in_failed_during_discovery_sum")
            .unwrap(),
        "1"
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_reboot_attempts_in_failed_during_discovery_count")
            .unwrap(),
        "1"
    );

    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.status.last_reboot_requested.is_some());
    let last_reboot_requested_time = host.status.last_reboot_requested.as_ref().unwrap().time;

    assert!(matches!(
        host.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown { .. },
        }
    ));

    // First wait for the lockdown state machine to reach WaitForDPUUp
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        5,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown {
                lockdown_info: model::machine::LockdownInfo {
                    state: model::machine::LockdownState::WaitForDPUUp,
                    mode: model::machine::LockdownMode::Enable,
                },
            },
        },
    )
    .await;

    // We use dpu_agent's health reporting as a signal that
    // DPU has rebooted.
    mh.network_configured(&env).await;

    // Now wait for validation state after DPU is up
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        10,
        ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::MachineValidating {
                    context: "Discovery".to_string(),
                    id: MachineValidationId::new(),
                    completed: 1,
                    total: 1,
                    is_enabled: true,
                },
            },
        },
    )
    .await;

    mh.machine_validation_completed().await;

    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        4,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
    )
    .await;
    let host = mh.host().db_machine(&env.pool).await;

    assert_ne!(
        last_reboot_requested_time,
        host.status.last_reboot_requested.as_ref().unwrap().time
    );

    let response = forge_agent_control(&env, mh.id).await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action, LegacyAction::Noop as i32);
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        1,
        ManagedHostState::Ready,
    )
    .await;
}

/// Check whether metrics that describe hardware/software versions of discovered machines
/// are emitted correctly
#[crate::sqlx_test]
async fn test_managed_host_version_metrics(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let hosts = [
        common::api_fixtures::create_managed_host(&env).await,
        common::api_fixtures::create_managed_host(&env).await,
    ];
    for host in &hosts {
        env.run_machine_state_controller_iteration_until_state_matches(
            &host.id,
            5,
            ManagedHostState::Ready,
        )
        .await;
    }
    // Metrics describe the snapshot before a transition; collect both Ready hosts.
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_gpus_in_use_count")
            .unwrap(),
        r#"{fresh="true"} 0"#
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_in_use_count")
            .unwrap(),
        r#"{fresh="true"} 0"#
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_hosts_usable_count")
            .unwrap(),
        r#"{fresh="true"} 2"#
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_gpus_usable_count")
            .unwrap(),
        r#"{fresh="true"} 2"#
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_gpus_total_count")
            .unwrap(),
        r#"{fresh="true"} 2"#
    );

    let mut health_status_metrics = env
        .test_meter
        .formatted_metrics("carbide_hosts_health_status_count");
    health_status_metrics.sort();
    assert_eq!(health_status_metrics.len(), 4);

    for expected in [
        r#"{fresh="true",healthy="false",in_use="false"} 0"#,
        r#"{fresh="true",healthy="true",in_use="false"} 2"#,
        r#"{fresh="true",healthy="false",in_use="true"} 0"#,
        r#"{fresh="true",healthy="true",in_use="true"} 0"#,
    ] {
        assert!(
            health_status_metrics.iter().any(|m| m.as_str() == expected),
            "Expected to find {expected}. Got {health_status_metrics:?}"
        );
    }

    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpu_firmware_version_count")
            .unwrap(),
        r#"{firmware_version="24.42.1000",fresh="true"} 2"#,
    );

    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_dpu_agent_version_count")
            .unwrap(),
        format!(r#"{{fresh="true",version="{TEST_DPU_AGENT_VERSION}"}} 2"#)
    );

    let mut inventory_metrics = env
        .test_meter
        .formatted_metrics("carbide_machine_inventory_component_version_count");
    inventory_metrics.sort();

    for expected in &[
        format!(r#"{{fresh="true",name="doca-hbn",version="{TEST_DOCA_HBN_VERSION}"}} 2"#),
        format!(
            r#"{{fresh="true",name="doca-telemetry",version="{TEST_DOCA_TELEMETRY_VERSION}"}} 2"#
        ),
    ] {
        assert!(
            inventory_metrics
                .iter()
                .any(|m| m.as_str() == expected.as_str()),
            "Expected to find {expected}. Got {inventory_metrics:?}"
        );
    }

    // Now that we track all hosts (including those without SKU as "unknown"),
    // we should have SKU metrics for the created hosts
    let sku_metrics = env
        .test_meter
        .formatted_metric("carbide_hosts_by_sku_count");
    assert_eq!(
        sku_metrics.unwrap(),
        r#"{device_type="unknown",fresh="true",sku="unknown"} 2"#
    );
}

/// Check that controller state reason is correct as we work through the states
#[crate::sqlx_test]
async fn test_state_outcome(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let mh = create_dpu_machine_in_waiting_for_network_install(&env, &host_config).await;

    let host_machine = mh.host().db_machine(&env.pool).await;
    let expected_state = ManagedHostState::DPUInit {
        dpu_states: model::machine::DpuInitStates {
            states: HashMap::from([(mh.dpu_ids[0], DpuInitState::WaitingForNetworkConfig)]),
        },
    };
    assert_eq!(
        host_machine.current_state(),
        &expected_state,
        "machine should be in DPUInit, waiting for network config"
    );
    assert!(
        matches!(
            host_machine.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Transition { .. })
        ),
        "Machine should have just transitioned into WaitingForNetworkConfig"
    );

    // Scout does its thing

    let _ = mh.dpu().forge_agent_control().await;

    // Now we're stuck waiting for DPU agent to run
    env.run_machine_state_controller_iteration().await;
    let host_machine = mh.host().db_machine(&env.pool).await;
    let outcome = host_machine.controller_state_outcome.unwrap();
    assert!(
        matches!(outcome, PersistentStateHandlerOutcome::Wait{ reason, source_ref: Some(source_ref) } if !reason.is_empty() && source_ref.file.ends_with("/handler.rs")),
        "Third iteration should be waiting for DPU agent, and include a wait reason and source reference",
    );
}

/// A DPU whose agent reports a critical alert (here, the HBN container missing)
/// keeps the host in `WaitingForNetworkConfig` even though it has applied the
/// current network config. The wait reason names the DPU and points at its health
/// alerts. Once the alert clears, the host moves on.
#[crate::sqlx_test]
async fn test_dpu_init_waits_on_dpu_health_alert(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let mh = create_dpu_machine_in_waiting_for_network_install(&env, &host_config).await;
    let dpu_id = mh.dpu_ids[0];

    // Scout does its thing, then the agent applies the current network config
    // while reporting that the HBN container does not exist.
    let _ = mh.dpu().forge_agent_control().await;
    let container_missing = rpc::health::HealthReport {
        source: "forge-dpu-agent".to_string(),
        triggered_by: None,
        observed_at: None,
        successes: vec![],
        alerts: vec![rpc::health::HealthProbeAlert {
            id: "ContainerExists".to_string(),
            target: None,
            in_alert_since: None,
            message: "HBN container not found".to_string(),
            tenant_message: None,
            classifications: vec![
                HealthAlertClassification::prevent_allocations().to_string(),
                HealthAlertClassification::prevent_host_state_changes().to_string(),
            ],
        }],
    };
    network_configured_with_health(&env, &dpu_id, Some(container_missing)).await;

    env.run_machine_state_controller_iteration().await;
    let host_machine = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host_machine.current_state(),
            ManagedHostState::DPUInit { dpu_states }
                if dpu_states.states == HashMap::from([(dpu_id, DpuInitState::WaitingForNetworkConfig)])
        ),
        "a blocking DPU alert should keep the host in WaitingForNetworkConfig, got {:?}",
        host_machine.current_state()
    );
    let outcome = host_machine
        .controller_state_outcome
        .expect("the controller should have recorded an outcome");
    assert!(
        matches!(
            &outcome,
            PersistentStateHandlerOutcome::Wait { reason, .. }
                if reason.contains(&dpu_id.to_string())
                    && reason.contains("check the DPU health alerts")
        ),
        "the wait reason should name the DPU and point at its health alerts, got {outcome:?}"
    );

    // The alert clears; the host is no longer held in this state.
    network_configured_with_health(&env, &dpu_id, None).await;
    env.run_machine_state_controller_iteration().await;
    let host_machine = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host_machine.current_state(),
            ManagedHostState::HostInit { .. }
        ),
        "with the alert cleared the host should leave DPUInit, got {:?}",
        host_machine.current_state()
    );
}

/// `Created` is the state every machine row begins in, and a machine rests
/// there until its initial state sync moves it along -- a just-created host
/// leaves as soon as its creation flow completes. The controller treats a
/// handling pass in that window as normal cadence: it records a Wait outcome
/// (never an error) and leaves the machine parked in Created.
#[crate::sqlx_test]
async fn test_host_in_created_waits_for_initial_state_sync(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // Rest the host in Created with a fresh state timestamp (well within the
    // Created SLA) and no recorded outcome, so the outcome read back below is
    // the one this handling pass produces.
    set_host_controller_state_stuck_in(&env, mh.id, &ManagedHostState::Created, 1).await;

    env.run_machine_state_controller_iteration().await;

    let host_machine = mh.host().db_machine(&env.pool).await;

    assert_eq!(
        host_machine.current_state(),
        &ManagedHostState::Created,
        "a host in Created should stay parked there until its initial state sync"
    );
    let outcome = host_machine
        .controller_state_outcome
        .expect("the controller should have handled the host and recorded an outcome");
    assert!(
        matches!(
            &outcome,
            PersistentStateHandlerOutcome::Wait { reason, .. } if !reason.is_empty()
        ),
        "handling a host in Created should record a Wait outcome with a reason, got {outcome:?}"
    );
}

/// The machine state controller deliberately dequeues predicted hosts --
/// machines site-explorer has minted from exploration reports before
/// discovery promotes them to full hosts. A handling pass over one resting in
/// `Created` is the same quiet Wait as for a full host: no error, and the
/// machine stays parked in Created.
#[crate::sqlx_test]
async fn test_predicted_host_parked_in_created_waits_for_initial_state_sync(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_zero_dpu_test_env(pool).await;

    let mock_host = ManagedHostConfig::zero_dpu();
    let inband_mac = *mock_host.non_dpu_macs.first().unwrap();
    let _mock = common::api_fixtures::site_explorer::ingest_zero_dpu_host_awaiting_first_lease(
        &env, mock_host,
    )
    .await?;

    // The pre-lease machine minted by ingestion: a PredictedHost-type id whose
    // interfaces are still predictions.
    let machine_id = {
        let predicted = db::predicted_machine_interface::find_by_mac_address(&env.pool, inband_mac)
            .await?
            .expect("zero-DPU ingest should have minted a predicted interface");
        HostMachineId::try_from(predicted.machine_id).unwrap()
    };
    assert!(
        machine_id.machine_type().is_predicted_host(),
        "the pre-lease machine should be a predicted host, got {machine_id}"
    );

    // Rest the predicted host in Created -- the state every machine row begins
    // in -- with a fresh state timestamp and no recorded outcome.
    set_host_controller_state_stuck_in(&env, machine_id, &ManagedHostState::Created, 1).await;

    env.run_machine_state_controller_iteration().await;

    let search_config = MachineSearchConfig {
        include_predicted_host: true,
        ..Default::default()
    };

    let machine = db::machine::find_one(&env.pool, &machine_id, search_config)
        .await?
        .expect("the predicted host machine should still exist");
    assert_eq!(
        machine.current_state(),
        &ManagedHostState::Created,
        "a predicted host should stay parked in Created until discovery promotes it"
    );
    let outcome = machine
        .controller_state_outcome
        .expect("the controller should have handled the predicted host and recorded an outcome");
    assert!(
        matches!(
            &outcome,
            PersistentStateHandlerOutcome::Wait { reason, .. } if !reason.is_empty()
        ),
        "handling a predicted host in Created should record a Wait outcome, got {outcome:?}"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_state_sla(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // When the Machine is in Ready state, there is no SLA
    let machine = mh.host().rpc_machine().await;
    let sla = machine.state_sla.as_ref().unwrap();
    assert!(!sla.time_in_state_above_sla);
    assert!(sla.sla.is_none());

    // Now do a Hack and move the Machine into a failed state - which has a SLA
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &mh.id,
        &ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::NoError,
                failed_at: chrono::Utc::now(),
                source: FailureSource::NoError,
            },
            machine_id: mh.id.into(),
            retry_count: 1,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    let machine = mh.host().rpc_machine().await;
    let sla = machine.state_sla.as_ref().unwrap();
    assert!(sla.time_in_state_above_sla);
    assert_eq!(sla.sla.unwrap(), std::time::Duration::from_secs(0).into());
}

/// test_measurement_failed_state_transition is used to test the state
/// machine changes surrounding measured boot, more specifically, making
/// sure the handle_measuring_state function works as expected, in terms
/// of being able to fluidly switch back and forth between Ready/Failed
/// states in reaction to measurement bundle management changes behind the
/// scenes via the API and/or CLI.
///
/// This includes the initial movement of a machine to Ready state after
/// initial attestation, "failure" of a machine (out of Ready state) into
/// a FailureCause::MeasurementsRetired state by retiring the bundle that
/// put it into Ready state, and then re-activating the bundle to move
/// the machine from ::Failed -> back to ::Ready.
#[crate::sqlx_test]
async fn test_measurement_failed_state_transition(pool: sqlx::PgPool) {
    // For this test case, we'll flip on attestation, which will
    // introduce the measurement states into the state machine (which
    // also includes additional steps that happen during `create_managed_host`.
    let mut config = get_config();
    config.attestation_enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    // add CA cert to pass attestation process
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    let mh = create_managed_host_with_ek(&env, TEST_TPM.ek_cert()).await;

    env.run_machine_state_controller_iteration().await;

    // This is kind of redundant since `create_managed_host` returns a machine
    // in Ready state, but, just to be super explicit...
    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(host.current_state(), ManagedHostState::Ready));

    // At this point there is an attested/measured machine in Ready state,
    // so get its bundle, retire it, run another iteration, and make sure
    // it's retired.
    let bundles_response = env
        .api
        .show_measurement_bundles(Request::new(
            rpc::protos::measured_boot::ShowMeasurementBundlesRequest {},
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(1, bundles_response.bundles.len());
    let bundle = MeasurementBundle::from_grpc(bundles_response.bundles[0].clone()).unwrap();
    assert_eq!(bundle.state, MeasurementBundleState::Active);
    let mut txn = env.db_txn().await;
    let retired_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        bundle.bundle_id,
        MeasurementBundleState::Retired,
    )
    .await
    .unwrap();
    assert_eq!(bundle.bundle_id, retired_bundle.bundle_id);
    assert_eq!(retired_bundle.state, MeasurementBundleState::Retired);
    txn.commit().await.unwrap();

    // .. and now flip it to retired.
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::MeasurementsRetired { .. },
                ..
            },
            ..
        }
    ));

    // ..and now reactivate the bundle.
    let mut txn = env.db_txn().await;
    let reactivated_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        retired_bundle.bundle_id,
        MeasurementBundleState::Active,
    )
    .await
    .unwrap();
    assert_eq!(retired_bundle.bundle_id, reactivated_bundle.bundle_id);
    txn.commit().await.unwrap();

    // ..and now flip it back.
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(host.current_state(), ManagedHostState::Ready));
}

// this is mostly copied from the one above
#[crate::sqlx_test]
async fn test_measurement_ready_to_retired_to_ca_fail_to_revoked_to_ready(pool: sqlx::PgPool) {
    // For this test case, we'll flip on attestation, which will
    // introduce the measurement states into the state machine (which
    // also includes additional steps that happen during `create_managed_host`.
    let mut config = get_config();
    config.attestation_enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    // add CA cert to pass attestation process
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    let inserted_cert = env
        .api
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert")
        .into_inner();

    let mh = create_managed_host_with_ek(&env, TEST_TPM.ek_cert()).await;

    env.run_machine_state_controller_iteration().await;

    // This is kind of redundant since `create_managed_host` returns a machine
    // in Ready state, but, just to be super explicit...
    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(host.current_state(), ManagedHostState::Ready));

    // At this point there is an attested/measured machine in Ready state,
    // so get its bundle, retire it, run another iteration, and make sure
    // it's retired.

    let bundles_response = env
        .api
        .show_measurement_bundles(Request::new(
            rpc::protos::measured_boot::ShowMeasurementBundlesRequest {},
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(1, bundles_response.bundles.len());
    let bundle = MeasurementBundle::from_grpc(bundles_response.bundles[0].clone()).unwrap();
    assert_eq!(bundle.state, MeasurementBundleState::Active);
    let mut txn = env.db_txn().await;
    let retired_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        bundle.bundle_id,
        MeasurementBundleState::Retired,
    )
    .await
    .unwrap();
    assert_eq!(bundle.bundle_id, retired_bundle.bundle_id);
    assert_eq!(retired_bundle.state, MeasurementBundleState::Retired);
    txn.commit().await.unwrap();

    // now trigger the state transition
    for _ in 0..5 {
        env.run_machine_state_controller_iteration().await;
    }

    // make sure the machine is in retired state
    let host = mh.host().db_machine(&env.pool).await;
    // and confirm that it is actually in the retired state
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::MeasurementsRetired { .. },
                ..
            },
            ..
        }
    ));

    // now remove the ca cert and resurrect the bundle
    // and try to move forward - this will now fail due to the lack
    // of ca cert
    let delete_ca_certs_request = tonic::Request::new(TpmCaCertId {
        ca_cert_id: inserted_cert.id.unwrap().ca_cert_id,
    });
    env.api
        .tpm_delete_ca_cert(delete_ca_certs_request)
        .await
        .unwrap();
    // "resurrect" the bundle
    let mut txn = env.db_txn().await;
    let reactivated_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        retired_bundle.bundle_id,
        MeasurementBundleState::Active,
    )
    .await
    .unwrap();
    assert_eq!(retired_bundle.bundle_id, reactivated_bundle.bundle_id);
    txn.commit().await.unwrap();

    for _ in 0..5 {
        env.run_machine_state_controller_iteration().await;
    }

    // check that it has failed as intended due to the lack of ca cert
    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::MeasurementsCAValidationFailed { .. },
                ..
            },
            ..
        }
    ));

    // ... and now re-insert the ca cert
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    env.api
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert");

    // before advancing the state, change the bundle state to revoked
    let mut txn = env.db_txn().await;
    let _revoked_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        bundle.bundle_id,
        MeasurementBundleState::Revoked,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // ... and trigger the state transition
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    // check we are in revoked state
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::MeasurementsRevoked { .. },
                ..
            },
            ..
        }
    ));

    // and now reactivate the state so that it would get to ready
    let _reactivated_bundle = db::measured_boot::bundle::set_state_for_id(
        &mut txn,
        retired_bundle.bundle_id,
        MeasurementBundleState::Active,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // ... and trigger the state transition
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(host.current_state(), ManagedHostState::Ready));
}

#[crate::sqlx_test]
async fn test_measurement_host_init_failed_to_waiting_for_measurements_to_pending_bundle_to_ready(
    pool: sqlx::PgPool,
) {
    let mut config = get_config();
    config.attestation_enabled = true;
    config.spdm.enabled = true;

    let mut overrides = TestEnvOverrides::with_config(config);

    // set NRAS verifier to fail
    let nras_appraisal_status = Arc::new(Mutex::new(nras::EarStatus::Contraindicated));

    overrides.nras_appraisal_status = Some(nras_appraisal_status.clone());

    let env = create_test_env_with_overrides(pool, overrides).await;

    // 1. create_dpu as usual
    // 2. start creating host until ca validation failure is encountered
    // 3. add ca certificate - we should recover from failure and go into Ready state

    let host_config = ManagedHostConfig {
        tpm_ek_cert: TpmEkCertificate::from(TEST_TPM.ek_cert().to_vec()),
        ..ManagedHostConfig::default()
    };

    let dpu_machine_id = create_dpu_machine(&env, &host_config).await;

    //--------
    let env = &env;

    let machine_interface_id = host_discover_dhcp(env, &host_config, &dpu_machine_id).await;

    let host_machine_id = host_discover_machine(env, &host_config, machine_interface_id).await;
    let mh = TestManagedHost {
        id: host_machine_id,
        dpu_ids: vec![dpu_machine_id],
        api: env.api.clone(),
    };

    // ---------------
    // now, since the CA has not been added, we should be stuck in the failed state
    for _ in 0..11 {
        env.run_machine_state_controller_iteration().await;
    }

    let mut txn = env.db_txn().await;

    let host = mh.host().db_machine(&mut txn).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: model::machine::FailureCause::MeasurementsCAValidationFailed { .. },
                ..
            },
            ..
        }
    ));
    // ----------
    // now add the CA cert, we should transition to waiting for measurements
    let add_ca_request = tonic::Request::new(TpmCaCert {
        ca_cert: TEST_TPM.ca_cert().to_vec(),
    });

    let _inserted_cert = env
        .api
        .tpm_add_ca_cert(add_ca_request)
        .await
        .expect("Failed to add CA cert")
        .into_inner();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&mut txn).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::Measuring {
                measuring_state: MeasuringState::WaitingForMeasurements
            }
        }
    ));
    //----------
    // now inject some measurement values

    let pcr_values: Vec<PcrRegisterValue> = vec![
        PcrRegisterValue {
            pcr_register: 0,
            sha_any: "aa".to_string(),
        },
        PcrRegisterValue {
            pcr_register: 1,
            sha_any: "bb".to_string(),
        },
    ];

    let _response = env
        .api
        .attest_candidate_machine(Request::new(
            rpc::protos::measured_boot::AttestCandidateMachineRequest {
                machine_id: host_machine_id.to_string(),
                pcr_values: convert_vec(pcr_values),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    // now we should be in pending bundle state
    let host = mh.host().db_machine(&mut txn).await;
    assert!(matches!(
        host.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::Measuring {
                measuring_state: MeasuringState::PendingBundle
            }
        }
    ));

    // now promote report to bundle
    let reports_response = env
        .api
        .show_measurement_reports(Request::new(
            rpc::protos::measured_boot::ShowMeasurementReportsRequest {},
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(1, reports_response.reports.len());
    let report = MeasurementReport::from_grpc(reports_response.reports[0].clone()).unwrap();

    let _promotion_response = env
        .api
        .promote_measurement_report(Request::new(
            rpc::protos::measured_boot::PromoteMeasurementReportRequest {
                report_id: Some(report.report_id),
                pcr_registers: "0,1".to_string(),
            },
        ))
        .await
        .unwrap();

    // ---------
    // now do the spdm attestation

    spdm_attestation_run_to_failed_then_to_success(
        env,
        nras_appraisal_status,
        &mh,
        &mut txn,
        |job_id| ManagedHostState::HostInit {
            machine_state: MachineState::SpdmMeasuring {
                spdm_measuring_state: SpdmMeasuringState::PollResult(job_id),
            },
        },
    )
    .await;

    // ---------
    // after the measurements are in, we should proceed to ready state
    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        5,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await;

    env.api
        .insert_machine_health_report(Request::new(InsertMachineHealthReportRequest {
            health_report_entry: Some(HealthReportEntry {
                report: Some(
                    HealthReport::empty(format!("{HARDWARE_HEALTH_OVERRIDE_PREFIX}health")).into(),
                ),
                ..Default::default()
            }),
            machine_id: Some(host_machine_id.into()),
        }))
        .await
        .expect("Failed to add hardware health report to newly created machine");

    let response = mh.host().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Retry(_))));
    assert_eq!(response.legacy_action, LegacyAction::Retry as i32);

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        3,
        ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::HostCleanup {
                boss_controller_id: None,
            },
            cleanup_context: CleanupContext::InitialDiscovery,
        },
    )
    .await;

    let response = mh.host().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Reset(_))));
    assert_eq!(response.legacy_action, LegacyAction::Reset as i32);

    env.api
        .cleanup_machine_completed(Request::new(rpc::MachineCleanupInfo {
            machine_id: Some(mh.id.into()),
            ..Default::default()
        }))
        .await
        .unwrap();

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        3,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await;

    let response = mh.host().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(response.legacy_action, LegacyAction::Discovery as i32);

    mh.host().discovery_completed().await;

    host_uefi_setup(env, host_machine_id.into()).await;

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        10,
        ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown {
                lockdown_info: model::machine::LockdownInfo {
                    state: model::machine::LockdownState::WaitForDPUUp,
                    mode: LockdownMode::Enable,
                },
            },
        },
    )
    .await;

    // We use forge_dpu_agent's health reporting as a signal that
    // DPU has rebooted.
    mh.network_configured(env).await;

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        10,
        ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::MachineValidating {
                    context: "Discovery".to_string(),
                    id: MachineValidationId::new(),
                    completed: 1,
                    total: 1,
                    is_enabled: env.config.machine_validation_config.enabled,
                },
            },
        },
    )
    .await;

    mh.machine_validation_completed().await;

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        4,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
    )
    .await;

    // This is what simulates a reboot being completed.
    let response = mh.host().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(response.legacy_action, LegacyAction::Noop as i32);

    env.run_machine_state_controller_iteration_until_state_matches(
        &host_machine_id,
        1,
        ManagedHostState::Ready,
    )
    .await;
}

/// Exercises WaitingForBiosJob state by configuring mock BMC to return a job ID from machine_setup.
/// Verifies that host reaches "Ready" and that state machine transitioned through WaitingForBiosJob.
#[crate::sqlx_test]
async fn test_bios_config_job_happy_path(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    env.redfish_sim
        .set_machine_setup_bios_job_id(Some("JID_BIOS_TEST_123".to_string()));
    env.redfish_sim.set_job_state_sequence(vec![
        libredfish::JobState::Scheduled,
        libredfish::JobState::Completed,
    ]);

    let mh = common::api_fixtures::create_managed_host(&env).await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(host.current_state(), ManagedHostState::Ready),
        "Expected host to reach Ready, but got: {:?}",
        host.current_state()
    );

    let history = mh.host().parsed_history(None).await;
    let went_through_bios_job = history.iter().any(|state| {
        matches!(
            state,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForBiosJob { .. },
            }
        )
    });
    assert!(
        went_through_bios_job,
        "Expected state history to include WaitingForBiosJob, but it did not. History: {:#?}",
        history
    );
}

/// A BIOS job that completes before the scheduling check skips the redundant
/// reboot and moves directly to BIOS verification.
#[crate::sqlx_test]
async fn test_wait_for_bios_job_scheduled_skips_reboot_for_completed_job(pool: sqlx::PgPool) {
    const RETRY_COUNT: u32 = 2;
    const TEST_BIOS_JOB_ID: &str = "JID_BIOS_ALREADY_COMPLETED";

    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    env.redfish_sim
        .set_job_state_sequence(vec![libredfish::JobState::Completed]);
    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForBiosJob {
                bios_config_info: BiosConfigInfo {
                    bios_job_id: Some(TEST_BIOS_JOB_ID.to_string()),
                    bios_config_state: BiosConfigState::WaitForBiosJobScheduled,
                    retry_count: RETRY_COUNT,
                },
            },
        },
        0,
    )
    .await;

    let redfish_timepoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::PollingBiosSetup {
                retry_count: RETRY_COUNT,
            },
        }
    );

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
        )),
        "an already-completed BIOS job should not trigger another reboot, got: {actions:?}"
    );
}

/// When HostInit/PollingBiosSetup is stuck, enter HandleBiosJobFailure recovery.
#[crate::sqlx_test]
async fn test_polling_bios_setup_stuck_enters_handle_bios_job_failure(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::PollingBiosSetup { retry_count: 0 },
        },
        16,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForBiosJob {
                    bios_config_info: BiosConfigInfo {
                        bios_job_id: None,
                        retry_count: 1,
                        bios_config_state: BiosConfigState::HandleBiosJobFailure {
                            power_state: PowerState::Off,
                            ..
                        },
                    },
                },
            }
        ),
        "expected stuck HostInit/PollingBiosSetup to enter HandleBiosJobFailure recovery, got: {:?}",
        host.current_state()
    );
}

/// Assigned/HostPlatformConfiguration/PollingBiosSetup stuck recovery enters HandleBiosJobFailure.
#[crate::sqlx_test]
async fn test_hpc_polling_bios_setup_stuck_enters_handle_bios_job_failure(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    create_instance(&env, &mh, false, segment_id).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::PollingBiosSetup {
                    retry_count: 0,
                },
            },
        },
        16,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::Assigned {
                instance_state: InstanceState::HostPlatformConfiguration {
                    platform_config_state: HostPlatformConfigurationState::WaitingForBiosJob {
                        bios_config_info: BiosConfigInfo {
                            bios_job_id: None,
                            retry_count: 1,
                            bios_config_state: BiosConfigState::HandleBiosJobFailure {
                                power_state: PowerState::Off,
                                ..
                            },
                        },
                    },
                },
            }
        ),
        "expected stuck Assigned/HostPlatformConfiguration/PollingBiosSetup to enter HandleBiosJobFailure recovery, got: {:?}",
        host.current_state()
    );
}

/// Assigned platform configuration should repair boot-order-only drift without
/// rerunning broad BIOS setup.
#[crate::sqlx_test]
async fn test_hpc_order_only_drift_skips_bios_configuration(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    create_instance(&env, &mh, false, segment_id).await;
    let host_id = mh.host().id;

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::CheckHostConfig,
            },
        },
        0,
    )
    .await;
    // CheckHostConfig requires a DPU observation associated with this host
    // state before Redfish results are trusted.
    mh.network_configured(&env).await;

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;
    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::Assigned {
                    instance_state: InstanceState::HostPlatformConfiguration {
                        platform_config_state: HostPlatformConfigurationState::SetBootOrder {
                            set_boot_order_info: SetBootOrderInfo {
                                set_boot_order_state: SetBootOrderState::SetBootOrder,
                                ..
                            },
                        },
                    },
                }
            ),
            "order-only drift should route directly to SetBootOrder, got: {:?}",
            host.current_state()
        );
    }

    env.run_machine_state_controller_iteration().await;
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::SetBootOrderDpuFirst { .. })),
        "assigned platform configuration should restore the drifted order, got: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::MachineSetup { .. })),
        "order-only drift should not rerun machine_setup, got: {actions:?}"
    );
}

/// Stuck HostInit/PollingBiosSetup recovery re-runs machine_setup and reaches HostInit/SetBootOrder.
#[crate::sqlx_test]
async fn test_polling_bios_setup_full_recovery_reruns_machine_setup_and_succeeds(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::PollingBiosSetup { retry_count: 0 },
        },
        16,
    )
    .await;

    let redfish_timepoint = env.redfish_sim.timepoint();

    // Escalate into HandleBiosJobFailure while BIOS still reports not ready.
    env.run_machine_state_controller_iteration().await;
    env.redfish_sim.set_is_bios_setup(true);

    // ForceOff records last_reboot_requested; backdate it so power_down_wait elapses in-process.
    env.run_machine_state_controller_iteration().await;
    {
        let host = mh.host().db_machine(&env.pool).await;
        update_time_params(&env.pool, &host, 1, None).await;
    }

    let mut reached_set_boot_order = false;
    for _ in 0..30 {
        env.run_machine_state_controller_iteration().await;

        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::SetBootOrder { .. },
            }
        ) {
            reached_set_boot_order = true;
            break;
        }

        if matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForLockdown {
                    lockdown_info: model::machine::LockdownInfo {
                        state: model::machine::LockdownState::WaitForDPUUp
                            | model::machine::LockdownState::TimeWaitForDPUDown,
                        ..
                    },
                },
            }
        ) {
            if host.status.last_reboot_requested.is_some() {
                update_time_params(&env.pool, &host, 1, None).await;
            }
            mh.network_configured(&env).await;
        }
    }
    if !reached_set_boot_order {
        let host = mh.host().db_machine(&env.pool).await;
        panic!(
            "expected recovery to reach HostInit/SetBootOrder, got: {:?}",
            host.current_state()
        );
    }

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::BmcReset(_))),
        "expected BMC reset during stuck HostInit/PollingBiosSetup recovery, got: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::MachineSetup { .. })),
        "expected machine_setup to be re-run after recovery, got: {actions:?}"
    );
}

/// Builds a test env wired for zero-DPU (NIC-mode) ingestion: the admin and
/// host-inband site prefixes are routable and the host-inband segment exists,
/// so a zero-DPU host's in-band NIC takes a real `machine_interfaces` row that
/// the boot-order phase can resolve. Mirrors `test_dhcp_allows_zero_dpu_host`.
async fn create_zero_dpu_test_env(pool: sqlx::PgPool) -> TestEnv {
    create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::default()).await
}

pub(in crate::tests) async fn create_zero_dpu_test_env_with_overrides(
    pool: sqlx::PgPool,
    mut overrides: TestEnvOverrides,
) -> TestEnv {
    overrides.site_prefixes = Some(vec![
        IpNetwork::new(
            FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.network(),
            FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.prefix(),
        )
        .unwrap(),
        IpNetwork::new(
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.network(),
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.prefix(),
        )
        .unwrap(),
    ]);

    let env = create_test_env_with_overrides(pool, overrides).await;
    create_host_inband_network_segment(&env.api, None).await;
    env
}

/// Places a host directly in HostInit/SetBootOrder at the start of the
/// boot-order flow, backdated so it reads as freshly entered.
async fn set_host_stuck_in_set_boot_order(env: &TestEnv, host_id: impl MachineIdSubtypeTrait) {
    set_host_controller_state_stuck_in(
        env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::SetBootOrder,
                    retry_count: 0,
                }),
            },
        },
        1,
    )
    .await;
}

/// Drives the machine state controller until the host leaves HostInit/SetBootOrder
/// for the next phase (HostInit/Measuring), returning whether it got there. A
/// zero-DPU host whose `HttpDev1` device dropped off the BMC's Redfish inventory
/// never reaches it unless SetBootOrder re-asserts `machine_setup`, so callers
/// assert on the result to distinguish recovery from a host wedged at CheckBootOrder.
async fn drive_until_past_set_boot_order(
    env: &TestEnv,
    mh: &TestManagedHost,
    max_iterations: usize,
) -> bool {
    for _ in 0..max_iterations {
        env.run_machine_state_controller_iteration().await;

        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::Measuring { .. },
            }
        ) {
            return true;
        }
    }
    false
}

/// The MAC of the zero-DPU host's in-band NIC -- the boot interface the
/// boot-order phase resolves and targets. Looked up by segment type (the same
/// way the admin boot-interface resolution tests locate it), since a zero-DPU
/// host boots from its HostInband NIC.
async fn host_inband_nic_mac(env: &TestEnv, host_id: impl MachineIdSubtypeTrait) -> MacAddress {
    db::machine_interface::find_by_machine_ids(&env.pool, &[host_id])
        .await
        .unwrap()
        .remove(&host_id)
        .expect("zero-DPU host should have interface rows")
        .into_iter()
        .find(|i| i.network_segment_type == Some(NetworkSegmentType::HostInband))
        .expect("zero-DPU host should have a HostInband interface")
        .mac_address
}

/// Replaces the fixture host's boot target with distinct operator intent.
///
/// Site Explorer initializes the durable target during ingestion. Using
/// `machine_desired_boot_interface::set` with a different MAC exercises the
/// normal intent path and guarantees a new version without force-reconcile.
async fn set_pending_boot_interface(
    env: &TestEnv,
    mh: &TestManagedHost,
) -> config_version::Versioned<MachineBootInterfaceTarget> {
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    let current = host
        .config
        .desired_boot_interface
        .as_ref()
        .expect("Site Explorer should initialize a durable boot target");
    let first_candidate = MacAddress::new([0x02, 0, 0, 0, 0xfe, 0x01]);
    let second_candidate = MacAddress::new([0x02, 0, 0, 0, 0xfe, 0x02]);
    let replacement_mac = if current.value.mac_address() == first_candidate {
        second_candidate
    } else {
        first_candidate
    };
    let replacement = MachineBootInterfaceTarget::MacOnly(replacement_mac);

    let pending = db::machine_desired_boot_interface::set(
        txn.as_mut(),
        &host.id.into(),
        &replacement,
        BootInterfaceSelectionSource::Operator,
    )
    .await
    .expect("setting distinct boot-interface intent should persist a new version")
    .desired;
    assert_ne!(
        pending.version, current.version,
        "distinct intent must create a pending desired version"
    );
    txn.commit().await.unwrap();
    pending
}

/// Makes a verified target eligible for periodic observation without changing
/// its desired or verified generation.
async fn backdate_boot_interface_observation(
    env: &TestEnv,
    managed_host: &TestManagedHost,
) -> Box<model::machine::StableHostMachine> {
    let mut txn = env.db_txn().await;
    let host_before = managed_host.host().db_machine(&mut txn).await;
    let desired_boot_interface = host_before
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have a desired boot interface");
    let verified_observation = host_before
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("fixture should have a verified boot interface");
    assert_eq!(
        verified_observation.config_version, desired_boot_interface.version,
        "periodic observation requires an already-verified generation"
    );

    let backdate_update = sqlx::query(
        "UPDATE machine_boot_interfaces \
         SET observed_at = CURRENT_TIMESTAMP - INTERVAL '100 years' \
         WHERE machine_id = $1 AND desired_version = verified_version",
    )
    .bind(host_before.id)
    .execute(txn.as_mut())
    .await
    .expect("backdating the verified boot-interface observation should succeed");
    assert_eq!(backdate_update.rows_affected(), 1);
    let backdated_host = managed_host.host().db_machine(&mut txn).await;
    txn.commit()
        .await
        .expect("backdated boot-interface observation should commit");
    backdated_host
}

/// Verifies that periodic observation stayed on the read-only Redfish boundary.
fn assert_read_only_boot_interface_observation(redfish_actions: &[RedfishSimAction]) {
    assert!(
        redfish_actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
        "the controller should read the boot order: {redfish_actions:?}"
    );
    assert!(
        redfish_actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::MachineSetup { .. }
                | RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::Power(_)
        )),
        "periodic observation must not mutate Redfish: {redfish_actions:?}"
    );
}

/// Verifies that periodic observation was skipped before any Redfish read or
/// mutation reached the host or its platform.
fn assert_no_boot_interface_observation(
    redfish_actions: &[RedfishSimAction],
    platform_actions: &[RedfishSimPlatformAction],
) {
    assert!(
        redfish_actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::IsBootOrderSetup { .. }
                | RedfishSimAction::MachineSetup { .. }
                | RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::Power(_)
        )),
        "periodic observation must skip Redfish entirely: {redfish_actions:?}"
    );
    assert!(
        platform_actions
            .iter()
            .all(|action| !matches!(action, RedfishSimPlatformAction::IsBiosSetup { .. })),
        "periodic observation must not inspect host BIOS: {platform_actions:?}"
    );
}

/// Replaces the fixture's DMI vendor so controller vendor branches can be
/// exercised after ordinary ingestion has completed.
async fn set_host_hardware_vendor(env: &TestEnv, mh: &TestManagedHost, vendor: &str) {
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    let mut hardware_info = host
        .status
        .hardware_info
        .expect("fixture host should have hardware information");
    hardware_info
        .dmi_data
        .as_mut()
        .expect("fixture host should have DMI information")
        .sys_vendor = vendor.to_string();
    db::machine_topology::set_topology_update_needed(txn.as_mut(), &host.id, true)
        .await
        .unwrap();
    db::machine_topology::create_or_update(txn.as_mut(), &host.id, &hardware_info)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

/// Replaces the controller handler with one that waits `uefi_boot_wait` for a
/// restarted host to finish UEFI boot. The fixture handler does not wait.
async fn set_uefi_boot_wait(env: &TestEnv, uefi_boot_wait: Duration) {
    let mut reachability = env.reachability_params;
    reachability.uefi_boot_wait = uefi_boot_wait;
    let handler = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
        .hardware_models(env.config.get_firmware_config())
        .reachability_params(reachability)
        .attestation_enabled(env.attestation_enabled)
        .dpu_enable_secure_boot(env.config.dpu_config.dpu_enable_secure_boot)
        .power_options_config(env.config.power_manager_options.clone().into())
        .build();
    env.override_machine_state_controller_handler(handler).await;
}

/// Moves the host's recorded restart request `age` into the past.
async fn age_restart_request(env: &TestEnv, mh: &TestManagedHost, age: Duration) {
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    let mut restart_request = host
        .status
        .last_reboot_requested
        .expect("the host restart should be recorded");
    restart_request.time -= age;
    db::machine::record_reboot_request(&mh.host().id, txn.as_mut(), &restart_request)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

/// A zero-DPU host skips the DPU reachability wait. Disable still polls before
/// platform configuration, while Enable preserves the established direct
/// validation path even when reported lockdown status is stale.
#[crate::sqlx_test]
async fn test_zero_dpu_lockdown_wait_preserves_mode_transition(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let polling = ManagedHostState::HostInit {
        machine_state: MachineState::WaitingForLockdown {
            lockdown_info: model::machine::LockdownInfo {
                state: model::machine::LockdownState::PollingLockdownStatus,
                mode: LockdownMode::Disable,
            },
        },
    };

    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown {
                lockdown_info: model::machine::LockdownInfo {
                    state: model::machine::LockdownState::TimeWaitForDPUDown,
                    mode: LockdownMode::Disable,
                },
            },
        },
        0,
    )
    .await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &polling);

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 0 },
        },
    );

    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown {
                lockdown_info: model::machine::LockdownInfo {
                    state: model::machine::LockdownState::TimeWaitForDPUDown,
                    mode: LockdownMode::Enable,
                },
            },
        },
        0,
    )
    .await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::MatchingSku(BomValidatingContext {
                machine_validation_context: Some(MachineValidationContext::Discovery),
                ..BomValidatingContext::default()
            }),
        },
    );
}

/// Discovery completion must not publish a transient Ready state while a
/// desired boot-interface version still needs controller convergence.
#[crate::sqlx_test]
async fn test_discovered_host_with_pending_boot_config_enters_convergence(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut host_config = ManagedHostConfig::zero_dpu();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(&env, host_config).await;
    set_host_hardware_vendor(&env, &mh, "Supermicro").await;
    let pending = set_pending_boot_interface(&env, &mh).await;

    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForLockdown {
                lockdown_info: model::machine::LockdownInfo {
                    state: model::machine::LockdownState::PollingLockdownStatus,
                    mode: LockdownMode::Enable,
                },
            },
        },
        0,
    )
    .await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    let lockdown_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version),
        "a locked Supermicro read must not publish boot verification"
    );
    assert!(
        !env.redfish_sim
            .actions_since(&lockdown_checkpoint)
            .all_hosts()
            .iter()
            .any(|action| matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
        "HostInit must defer Supermicro verification until the unlocked Ready flow"
    );

    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        },
        0,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value,
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::Prepare,
        },
    );
}

/// `ReadyBootConfigState::Prepare` owns DPU action ordering, so generic restart
/// verification cannot reboot a DPU before it consumes the current network
/// status snapshot.
#[crate::sqlx_test]
async fn test_ready_boot_config_defers_dpu_restart_verification(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::default()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let prepare = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::Prepare,
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &prepare, 0).await;
    common::api_fixtures::network_configured(&env, &mh.dpu_ids).await;

    let threshold_retry = MachineLastRebootRequested {
        time: Utc::now(),
        mode: MachineLastRebootRequestedMode::Reboot,
        restart_verified: Some(false),
        verification_attempts: Some(2),
    };
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(&mh.dpu().id, txn.as_mut(), &threshold_retry)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;

    let dpu_retry = mh
        .dpu()
        .db_machine(&env.pool)
        .await
        .status
        .last_reboot_requested
        .expect("DPU restart verification should remain pending");
    assert_eq!(dpu_retry.time, threshold_retry.time);
    assert_eq!(dpu_retry.mode, threshold_retry.mode);
    assert_eq!(dpu_retry.restart_verified, threshold_retry.restart_verified);
    assert_eq!(
        dpu_retry.verification_attempts,
        threshold_retry.verification_attempts,
    );
    assert_eq!(
        mh.host().db_machine(&env.pool).await.current_state(),
        &ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value,
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::LockHost {
                post_lock_action: None,
                recovery: None,
            },
        },
        "Prepare should continue with the synchronized snapshot",
    );
    assert!(
        !env.redfish_sim
            .actions_since(&checkpoint)
            .all_hosts()
            .iter()
            .any(|action| matches!(
                action,
                RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
            )),
        "generic restart verification must not reboot a DPU during boot convergence",
    );
}

/// `ReadyBootConfigState::Prepare` waits for current network status from every
/// DPU in the host topology while keeping maintenance available.
#[crate::sqlx_test]
async fn test_ready_boot_config_waits_for_all_dpu_network_config_versions(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh =
        create_managed_host_with_config(&env, ManagedHostConfig::default().with_dpu_count(2)).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let prepare = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::Prepare,
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &prepare, 0).await;

    // Give both DPUs observations newer than Prepare, then advance the host
    // network configuration version and update only one observation.
    common::api_fixtures::network_configured(&env, &mh.dpu_ids).await;

    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &host.id,
            host.network_config.version,
            &host.network_config.value,
        )
        .await
        .expect("network configuration generation should advance"),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    common::api_fixtures::network_configured_with_health(&env, &mh.dpu_ids[0], None).await;

    let redfish_checkpoint = env.redfish_sim.timepoint();
    let redfish_client_count = env.redfish_sim.create_client_calls().len();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &prepare);
    assert!(matches!(
        &host.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason == "Waiting for every DPU in the host topology to apply the current host network configuration"
    ));

    assert!(
        env.redfish_sim
            .actions_since(&redfish_checkpoint)
            .all_hosts()
            .is_empty(),
        "one stale DPU must prevent Redfish actions",
    );
    assert_eq!(
        env.redfish_sim.create_client_calls().len(),
        redfish_client_count,
        "one current DPU is not enough to create a Redfish client",
    );

    let mut txn = env.db_txn().await;
    db::machine::set_machine_maintenance_requested(
        txn.as_mut(),
        mh.host().id,
        "test",
        MachineMaintenanceOperation::PowerOff { graceful: true },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let machine = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        machine.current_state(),
        &ManagedHostState::Maintenance {
            operation: MachineMaintenanceOperation::PowerOff { graceful: true },
            request: machine.machine_maintenance_requested.clone(),
        },
        "maintenance must remain available while Prepare waits",
    );
}

/// A Supermicro host with stale DPU network status after unlocking restores
/// lockdown and returns to `Prepare` even if that status becomes current during
/// cleanup.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_config_stale_dpu_status_returns_to_prepare_after_cleanup(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let mut host_config = ManagedHostConfig::default();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(&env, host_config).await;
    set_host_hardware_vendor(&env, &mh, "Supermicro").await;
    // Lockdown restoration must not be held for the UEFI boot wait that
    // follows the restart request this test records while in `LockHost`.
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let boot_configuring = |boot_config_state| ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state,
    };
    let prepare = boot_configuring(ReadyBootConfigState::Prepare);
    let unlocking = boot_configuring(ReadyBootConfigState::UnlockHost {
        unlock_host_state: model::machine::UnlockHostState::DisableLockdown,
    });
    let locking = boot_configuring(ReadyBootConfigState::LockHost {
        post_lock_action: Some(ReadyBootConfigPostLockAction::ReturnToPrepare),
        recovery: None,
    });

    set_host_controller_state_stuck_in(&env, mh.host().id, &unlocking, 0).await;
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &host.id,
            host.network_config.version,
            &host.network_config.value,
        )
        .await
        .expect("network configuration generation should advance"),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    env.run_machine_state_controller_iteration().await;
    assert_eq!(
        mh.host().db_machine(&env.pool).await.current_state(),
        &locking,
        "stale DPU network status after UnlockHost must first persist cleanup",
    );

    // The cleanup decision is persisted. Current DPU network status on the next
    // iteration must not let Supermicro's successful LockHost shortcut publish
    // a boot verification that never happened.
    common::api_fixtures::network_configured(&env, &mh.dpu_ids).await;
    let threshold_retry = MachineLastRebootRequested {
        time: Utc::now(),
        mode: MachineLastRebootRequestedMode::Reboot,
        restart_verified: Some(false),
        verification_attempts: Some(2),
    };
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(&mh.host().id, txn.as_mut(), &threshold_retry)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let cleanup_checkpoint = env.redfish_sim.timepoint();
    // Persist the shared recovery deadline before restoration effects.
    env.run_machine_state_controller_iteration().await;

    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &prepare,
        "LockHost must restore policy and return to Prepare",
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version),
        "cleanup must not publish a boot verification",
    );
    let deferred_retry = host
        .status
        .last_reboot_requested
        .expect("restart verification should remain deferred during cleanup");
    assert_eq!(deferred_retry.restart_verified, Some(false));
    assert_eq!(deferred_retry.verification_attempts, Some(2));

    assert!(
        !env.redfish_sim
            .actions_since(&cleanup_checkpoint)
            .all_hosts()
            .iter()
            .any(|action| matches!(
                action,
                RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
            )),
        "restart verification must not reboot the host before cleanup completes",
    );

    assert_eq!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .filter(|state| **state == libredfish::EnabledDisabled::Enabled)
            .count(),
        1,
        "LockHost must restore the host policy before returning to Prepare",
    );
}

/// Supermicro boot-order reads can be stale under lockdown. Ready must create
/// its exact verification while unlocked, then retain that proof while
/// restoring lockdown instead of trusting a contradictory locked read.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_config_uses_unlocked_verification(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut host_config = ManagedHostConfig::zero_dpu();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(&env, host_config).await;
    set_host_hardware_vendor(&env, &mh, "Supermicro").await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let expected_mac = pending.value.mac_address().to_string();
    let locking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: None,
            recovery: None,
        },
    };

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    let convergence_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration_until_state_matches(&mh.id, 10, locking.clone())
        .await;

    let history = mh.host().parsed_history(None).await;
    assert!(
        history.iter().any(|state| matches!(
            state,
            ManagedHostState::BootConfiguring {
                desired_version,
                boot_config_state: ReadyBootConfigState::UnlockHost { .. },
                ..
            } if *desired_version == pending.version
        )),
        "Supermicro convergence must pass through the unlock choreography: {history:#?}"
    );
    let convergence_actions = env
        .redfish_sim
        .actions_since(&convergence_checkpoint)
        .all_hosts();
    assert!(
        convergence_actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
        )),
        "Supermicro must reboot after lockdown is disabled: {convergence_actions:?}"
    );
    assert!(
        convergence_actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
                if boot_interface_mac == &expected_mac
        )),
        "Supermicro must verify the exact target before relocking: {convergence_actions:?}"
    );

    // Model the stale locked view reported by Supermicro after the durable
    // unlocked verification has advanced the controller to LockHost.
    env.redfish_sim.set_is_boot_order_setup(false);
    let lock_checkpoint = env.redfish_sim.timepoint();
    // Persist the shared recovery deadline before restoration effects.
    env.run_machine_state_controller_iteration().await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
    assert_eq!(host.pending_boot_interface_config_version(), None);
    assert_eq!(
        host.status
            .boot_interface_status_observation
            .as_ref()
            .map(|observation| observation.config_version),
        Some(pending.version),
    );

    let lock_actions = env.redfish_sim.actions_since(&lock_checkpoint).all_hosts();
    assert!(
        !lock_actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
        "LockHost must not replace the durable unlocked proof with a stale locked read: {lock_actions:?}"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "the target must be verified only after lockdown is restored"
    );
}

/// A Supermicro boot-order read is exact only after the host boots with
/// lockdown disabled. Whichever repair restarts the host during Ready
/// convergence, the read that verifies the target, and the lockdown
/// restoration behind it, must be given the UEFI boot wait; otherwise the
/// target is published as verified, and the host returned to Ready, while it is
/// still in POST.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_config_waits_for_uefi_boot_before_verification(
    pool: sqlx::PgPool,
) {
    struct RestartRoute {
        scenario: &'static str,
        /// What the exact read after the unlock choreography finds.
        bios_setup: bool,
        boot_order_setup: bool,
        /// The substate persisted by the iteration that restarts the host.
        restarted: ReadyBootConfigState,
    }

    let env = create_zero_dpu_test_env(pool).await;
    let mut host_config = ManagedHostConfig::zero_dpu();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(&env, host_config).await;
    set_host_hardware_vendor(&env, &mh, "Supermicro").await;
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;

    for RestartRoute {
        scenario,
        bios_setup,
        boot_order_setup,
        restarted,
    } in [
        RestartRoute {
            scenario: "boot-order write",
            bios_setup: true,
            boot_order_setup: false,
            restarted: ReadyBootConfigState::SetBootOrder {
                set_boot_order_info: SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::WaitForSetBootOrderJobCompletion,
                    retry_count: 0,
                },
            },
        },
        RestartRoute {
            scenario: "BIOS repair",
            bios_setup: false,
            boot_order_setup: true,
            restarted: ReadyBootConfigState::PollingBiosSetup { retry_count: 0 },
        },
    ] {
        let pending = set_pending_boot_interface(&env, &mh).await;
        let boot_configuring = |boot_config_state| ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value.clone(),
            post_lock_verification_retry_count: 0,
            boot_config_state,
        };
        let verifying = boot_configuring(ReadyBootConfigState::SetBootOrder {
            set_boot_order_info: SetBootOrderInfo {
                set_boot_order_jid: None,
                set_boot_order_state: SetBootOrderState::CheckBootOrder,
                retry_count: 0,
            },
        });

        // The unlock choreography is complete: its restart has had the UEFI
        // boot wait, and the exact read that follows finds the drift.
        age_restart_request(&env, &mh, Duration::minutes(2)).await;
        set_host_controller_state_stuck_in(
            &env,
            mh.host().id,
            &boot_configuring(ReadyBootConfigState::CheckHostConfig),
            0,
        )
        .await;
        env.redfish_sim.set_is_bios_setup(bios_setup);
        env.redfish_sim.set_is_boot_order_setup(boot_order_setup);
        env.redfish_sim
            .set_lockdown(libredfish::EnabledDisabled::Disabled);

        env.run_machine_state_controller_iteration_until_state_matches(
            &mh.id,
            10,
            boot_configuring(restarted),
        )
        .await;

        // The BMC reports the repair in effect while the host is still in POST.
        env.redfish_sim.set_is_bios_setup(true);
        env.run_machine_state_controller_iteration_until_state_matches(
            &mh.id,
            10,
            verifying.clone(),
        )
        .await;
        let verification_checkpoint = env.redfish_sim.timepoint();

        // Three iterations are enough to verify the target, restore lockdown,
        // and return to Ready once nothing holds the controller in this substate.
        for _ in 0..3 {
            env.run_machine_state_controller_iteration().await;
        }

        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &verifying,
            "{scenario}: the restart that applies the repair must be given the UEFI boot wait"
        );
        assert!(
            matches!(
                host.controller_state_outcome.as_ref(),
                Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                    if reason.contains("before verifying boot configuration")
            ),
            "{scenario}: {:?}",
            host.controller_state_outcome
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version),
            "{scenario}: a boot configuration UEFI has not booted with must not be published as verified"
        );
        let waiting_actions = env
            .redfish_sim
            .actions_since(&verification_checkpoint)
            .all_hosts();
        assert!(
            !waiting_actions
                .iter()
                .any(|action| matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
            "{scenario}: the verification read must wait for UEFI boot: {waiting_actions:?}"
        );

        age_restart_request(&env, &mh, Duration::minutes(2)).await;
        env.run_machine_state_controller_iteration_until_state_matches(
            &mh.id,
            10,
            ManagedHostState::Ready,
        )
        .await;
    }
}

/// `CheckHostConfig` takes the lock proof too, so its read must be given the
/// same UEFI boot wait while the latest restart request is still recent.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_config_check_host_config_waits_for_uefi_boot(
    pool: sqlx::PgPool,
) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut host_config = ManagedHostConfig::zero_dpu();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(&env, host_config).await;
    set_host_hardware_vendor(&env, &mh, "Supermicro").await;
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;

    // Ingestion restarted the host within the wait, and the BMC already
    // reports the desired configuration in effect.
    let pending = set_pending_boot_interface(&env, &mh).await;
    let checking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::CheckHostConfig,
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &checking, 0).await;
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);

    // Three iterations would verify the target, restore lockdown, and return
    // to Ready if nothing held the controller in this substate.
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &checking);
    assert!(
        matches!(
            host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                if reason.contains("before verifying boot configuration")
        ),
        "{:?}",
        host.controller_state_outcome
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version),
        "a boot configuration UEFI has not booted with must not be published as verified"
    );
}

/// A pending desired version on an unassigned Ready host is fully owned by the
/// state controller: it persists each convergence phase, repairs Redfish,
/// restores lockdown, and only then records the exact desired version verified.
#[crate::sqlx_test]
async fn test_ready_converges_pending_desired_boot_interface(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let expected_mac = pending.value.mac_address().to_string();
    // This host is not Supermicro, so a configured UEFI boot wait must not
    // hold its boot verification. If it did, the host would not reach Ready.
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    let checkpoint = env.redfish_sim.timepoint();
    let reconciliation_started_at = Utc::now();

    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &ManagedHostState::BootConfiguring {
                desired_version: pending.version,
                desired_boot_interface: pending.value.clone(),
                post_lock_verification_retry_count: 0,
                boot_config_state: ReadyBootConfigState::Prepare,
            },
            "Ready must persist the captured target before Redfish work"
        );
        assert_ne!(
            host.status
                .boot_interface_status_observation
                .as_ref()
                .map(|observation| observation.config_version),
            Some(pending.version),
            "entering BootConfiguring is not itself a Redfish verification"
        );
    }

    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        20,
        ManagedHostState::Ready,
    )
    .await;

    let host = mh.host().db_machine(&env.pool).await;
    let persisted_desired = host
        .config
        .desired_boot_interface
        .as_ref()
        .expect("convergence must retain operator intent");
    assert_eq!(persisted_desired.version, pending.version);
    assert_eq!(persisted_desired.value, pending.value);
    let observation = host
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("successful convergence should record a Redfish observation");
    assert_eq!(
        observation.config_version, pending.version,
        "only the exact desired version that was checked may be marked verified"
    );
    assert!(
        observation.observed_at >= reconciliation_started_at,
        "verification must come from this convergence pass"
    );
    assert!(
        !observation.assumed,
        "controller verification must replace any migration-assumed baseline"
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        None,
        "the verified host should no longer have pending boot intent"
    );

    let history = mh.host().parsed_history(None).await;
    let prepare_index = history
        .iter()
        .position(|state| {
            matches!(
                state,
                ManagedHostState::BootConfiguring {
                    desired_version,
                    desired_boot_interface,
                    boot_config_state: ReadyBootConfigState::Prepare,
                    ..
                } if *desired_version == pending.version
                    && desired_boot_interface == &pending.value
            )
        })
        .expect("Ready should persist BootConfiguring/Prepare");
    let set_order_index = history
        .iter()
        .position(|state| {
            matches!(
                state,
                ManagedHostState::BootConfiguring {
                    desired_version,
                    desired_boot_interface,
                    boot_config_state: ReadyBootConfigState::SetBootOrder { .. },
                    ..
                } if *desired_version == pending.version
                    && desired_boot_interface == &pending.value
            )
        })
        .expect("boot-order drift should persist its remediation substate");
    let lock_index = history
        .iter()
        .position(|state| {
            matches!(
                state,
                ManagedHostState::BootConfiguring {
                    desired_version,
                    desired_boot_interface,
                    boot_config_state: ReadyBootConfigState::LockHost {
                        post_lock_action: None,
                        recovery: None,
                    },
                    ..
                } if *desired_version == pending.version
                    && desired_boot_interface == &pending.value
            )
        })
        .expect("successful repair should persist LockHost before verification");
    assert!(
        prepare_index < set_order_index && set_order_index < lock_index,
        "persisted convergence phases should retain their causal order: {history:#?}"
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::SetBootOrderDpuFirst { boot_interface_mac }
                if boot_interface_mac == &expected_mac
        )),
        "the controller should repair the desired target's boot order: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
        )),
        "boot-order remediation should reboot to apply the change: {actions:?}"
    );
    assert!(
        actions
            .iter()
            .filter(|action| matches!(
                action,
                RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
                    if boot_interface_mac == &expected_mac
            ))
            .count()
            >= 2,
        "the controller should observe the desired target before repair and again at final verification: {actions:?}"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "the BMC must be locked before the desired version is published as verified"
    );
}

/// A correct ordinary host proves its target before opening lockdown and must
/// not issue any boot mutation or reboot.
#[crate::sqlx_test]
async fn test_ready_boot_config_skips_unlock_when_already_correct(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let expected_mac = pending.value.mac_address().to_string();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        5,
        ManagedHostState::Ready,
    )
    .await;

    let host = mh.host().db_machine(&env.pool).await;
    let observation = host
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("the already-correct target should be verified");
    assert_eq!(observation.config_version, pending.version);
    assert!(!observation.assumed);

    let history = mh.host().parsed_history(None).await;
    assert!(history.iter().any(|state| matches!(
        state,
        ManagedHostState::BootConfiguring {
            desired_version,
            boot_config_state: ReadyBootConfigState::LockHost {
                post_lock_action: None,
                recovery: None,
            },
            ..
        } if *desired_version == pending.version
    )));
    assert!(
        !history.iter().any(|state| matches!(
            state,
            ManagedHostState::BootConfiguring {
                desired_version,
                boot_config_state:
                    ReadyBootConfigState::UnlockHost { .. }
                    | ReadyBootConfigState::ConfigureBios { .. }
                    | ReadyBootConfigState::SetBootOrder { .. },
                ..
            } if *desired_version == pending.version
        )),
        "an already-correct ordinary host should not be opened or mutated: {history:#?}"
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions
            .iter()
            .filter(|action| matches!(
                action,
                RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
                    if boot_interface_mac == &expected_mac
            ))
            .count()
            >= 2,
        "the target should be observed before cleanup and at final verification: {actions:?}"
    );
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::MachineSetup { .. }
                | RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::Power(_)
        )),
        "the correct fast path must remain observation-only: {actions:?}"
    );
}

#[crate::sqlx_test]
async fn test_ending_maintenance_reverifies_a_correct_host_without_mutating_it(pool: sqlx::PgPool) {
    let mut config = crate::tests::common::api_fixtures::get_config();
    config.maintenance_end_boot_config_recheck_enabled = true;
    let overrides = TestEnvOverrides::with_config(config);
    let env = create_zero_dpu_test_env_with_overrides(pool, overrides).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let maintenance = |operation: rpc::forge::MaintenanceOperation| {
        tonic::Request::new(rpc::forge::MaintenanceRequest {
            operation: operation.into(),
            host_id: Some(mh.id.into()),
            reference: Some("https://jira.example.com/ABC-123".to_string()),
        })
    };
    env.api
        .set_maintenance(maintenance(rpc::forge::MaintenanceOperation::Enable))
        .await
        .unwrap();
    env.api
        .set_maintenance(maintenance(rpc::forge::MaintenanceOperation::Disable))
        .await
        .unwrap();
    let pending = mh
        .host()
        .db_machine(&env.pool)
        .await
        .pending_boot_interface_config_version()
        .expect("ending maintenance should open a pending boot configuration");
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        5,
        ManagedHostState::Ready,
    )
    .await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.pending_boot_interface_config_version(), None);
    assert_eq!(
        host.status
            .boot_interface_status_observation
            .as_ref()
            .map(|observation| observation.config_version),
        Some(pending),
        "the re-verified generation should be recorded as observed"
    );
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::MachineSetup { .. }
                | RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::Power(_)
        )),
        "re-verifying a correct host must not write BIOS, change boot order or reboot: {actions:?}"
    );
}

/// A periodic observation of an unchanged target refreshes only its observation
/// metadata. It does not create a new desired generation, enter convergence,
/// or issue any Redfish mutation.
#[crate::sqlx_test]
async fn test_ready_periodic_boot_interface_observation_refreshes_verified_observation(
    pool: sqlx::PgPool,
) {
    let env = create_zero_dpu_test_env(pool).await;
    let managed_host = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_before = backdate_boot_interface_observation(&env, &managed_host).await;
    let desired_before = host_before
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have desired boot intent")
        .clone();
    let observed_at_before = host_before
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("fixture should have a verified boot interface")
        .observed_at;
    let expected_mac = desired_before.value.mac_address().to_string();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    let redfish_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host_after = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(host_after.current_state(), &ManagedHostState::Ready);
    assert_eq!(host_after.current_version(), host_before.current_version());
    assert_eq!(host_after.version, host_before.version);
    let desired_after = host_after
        .config
        .desired_boot_interface
        .as_ref()
        .expect("a successful observation must retain desired intent");
    assert_eq!(desired_after.version, desired_before.version);
    assert_eq!(desired_after.value, desired_before.value);
    let refreshed_observation = host_after
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("the periodically observed target should remain verified");
    assert_eq!(refreshed_observation.config_version, desired_before.version);
    assert!(
        refreshed_observation.observed_at > observed_at_before,
        "a successful periodic read should refresh its observation timestamp"
    );
    assert!(!refreshed_observation.assumed);

    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert!(redfish_actions.iter().any(|action| matches!(
        action,
        RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
            if boot_interface_mac == &expected_mac
    )));
    assert_read_only_boot_interface_observation(&redfish_actions);

    let redfish_client_count_after = env.redfish_sim.create_client_calls().len();
    env.run_machine_state_controller_iteration().await;
    assert_eq!(
        env.redfish_sim.create_client_calls().len(),
        redfish_client_count_after,
        "a fresh observation should suppress another Redfish read"
    );
}

/// A managed DPU can disappear from the host's Redfish boot view during a
/// restart. Periodic observation skips Redfish until every DPU has a network
/// observation from the current host state inside the freshness threshold.
#[crate::sqlx_test]
async fn test_ready_periodic_boot_interface_observation_waits_for_fresh_dpu_network_observations(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host_with_config(&env, ManagedHostConfig::default()).await;
    backdate_boot_interface_observation(&env, &managed_host).await;
    set_host_controller_state_stuck_in(&env, managed_host.host().id, &ManagedHostState::Ready, 0)
        .await;

    let snapshot_before = managed_host.snapshot(&mut env.db_reader()).await;
    assert!(!snapshot_before.dpu_snapshots.is_empty());
    assert!(snapshot_before.dpu_snapshots.iter().all(|dpu_snapshot| {
        dpu_snapshot
            .network_status_observation
            .as_ref()
            .is_none_or(|dpu_network_observation| {
                dpu_network_observation.observed_at
                    < snapshot_before.host_snapshot.state.version.timestamp()
            })
    }));
    let desired_before = snapshot_before
        .host_snapshot
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have desired boot intent")
        .clone();
    let observation_before = snapshot_before
        .host_snapshot
        .status
        .boot_interface_status_observation
        .clone();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    let platform_action_count_before = env.redfish_sim.platform_actions().len();
    let redfish_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host_after = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(host_after.current_state(), &ManagedHostState::Ready);
    let desired_after = host_after
        .config
        .desired_boot_interface
        .as_ref()
        .expect("skipped observation must retain desired boot intent");
    assert_eq!(desired_after.version, desired_before.version);
    assert_eq!(desired_after.value, desired_before.value);
    assert_eq!(
        host_after.status.boot_interface_status_observation,
        observation_before
    );

    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_no_boot_interface_observation(
        &redfish_actions,
        &env.redfish_sim.platform_actions()[platform_action_count_before..],
    );
}

/// A periodic mismatch opens a fresh generation for the exact same target.
/// Ready records the drift as a new pending generation, then enters the
/// existing convergence state on its next controller sweep.
#[crate::sqlx_test]
async fn test_ready_periodic_boot_interface_drift_reenters_convergence(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let managed_host = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_before = backdate_boot_interface_observation(&env, &managed_host).await;
    let desired_before = host_before
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have desired boot intent")
        .clone();
    let observation_before = host_before
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("fixture should have a verified boot interface")
        .clone();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    let redfish_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host_after = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(host_after.current_state(), &ManagedHostState::Ready);
    assert_eq!(host_after.current_version(), host_before.current_version());
    let pending_desired = host_after
        .config
        .desired_boot_interface
        .as_ref()
        .expect("drift should reopen desired boot intent")
        .clone();
    assert_ne!(pending_desired.version, desired_before.version);
    assert_eq!(
        pending_desired.value, desired_before.value,
        "drift must preserve the exact operator-selected target"
    );
    assert_eq!(
        host_after.status.boot_interface_status_observation.as_ref(),
        Some(&observation_before),
        "the last successful observation remains valid historical status"
    );
    assert_eq!(
        host_after.pending_boot_interface_config_version(),
        Some(pending_desired.version)
    );

    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_read_only_boot_interface_observation(&redfish_actions);

    env.run_machine_state_controller_iteration().await;

    let host_in_convergence = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(
        host_in_convergence.current_state(),
        &ManagedHostState::BootConfiguring {
            desired_version: pending_desired.version,
            desired_boot_interface: pending_desired.value,
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::Prepare,
        },
        "the next Ready sweep should hand the pending target to existing convergence"
    );
}

/// Assigned hosts record the same drift without entering a disruptive repair
/// flow. The pending generation remains for Ready to converge after release.
#[crate::sqlx_test]
async fn test_assigned_periodic_boot_interface_drift_defers_convergence(pool: sqlx::PgPool) {
    let (env, managed_host) = zero_dpu_host_with_instance(pool).await;
    set_assigned_state(&env, &managed_host.id, InstanceState::Ready).await;
    let host_before = backdate_boot_interface_observation(&env, &managed_host).await;
    let desired_before = host_before
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have desired boot intent")
        .clone();

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    let redfish_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host_after = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(
        host_after.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        }
    );
    assert_eq!(host_after.current_version(), host_before.current_version());
    let pending_desired = host_after
        .config
        .desired_boot_interface
        .as_ref()
        .expect("assigned drift should persist pending intent");
    assert_eq!(
        pending_desired.value, desired_before.value,
        "assigned drift must preserve the exact operator-selected target"
    );
    assert_ne!(pending_desired.version, desired_before.version);
    assert_eq!(
        host_after.pending_boot_interface_config_version(),
        Some(pending_desired.version)
    );

    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_read_only_boot_interface_observation(&redfish_actions);
}

async fn load_test_host(
    env: &TestEnv,
    managed_host: &TestManagedHost,
) -> Box<model::machine::StableHostMachine> {
    managed_host.host().db_machine(&env.pool).await
}

/// A pending tenant iPXE handoff retries without resetting its Ready retry budget.
#[crate::sqlx_test]
async fn test_assigned_ready_retries_pending_provisioning_boot(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let mut os = default_os_config();
    os.phone_home_enabled = true;
    mh.instance_builer(&env)
        .config(rpc::InstanceConfig {
            tenant: Some(default_tenant_config()),
            os: Some(os),
            network: Some(single_interface_network_config(segment_id)),
            infiniband: None,
            nvlink: None,
            spxconfig: None,
            network_security_group_id: None,
            dpu_extension_services: None,
            power_profile: None,
        })
        .build()
        .await;

    let host = load_test_host(&env, &mh).await;
    let initial_reboot_request = host
        .status
        .last_reboot_requested
        .as_ref()
        .expect("instance provisioning should have requested a reboot")
        .time;
    // Test retry periods are clamped to one minute. Age Ready five minutes while leaving the last
    // request two minutes old so this retry lands on the fourth round, where the shared policy
    // would otherwise start a separate power off and power on sequence.
    update_time_params(
        &env.pool,
        &host,
        5,
        Some(initial_reboot_request - Duration::minutes(2)),
    )
    .await;

    backdate_boot_interface_observation(&env, &mh).await;
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    let redfish_checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_read_only_boot_interface_observation(&redfish_actions);

    let host_before_retry = load_test_host(&env, &mh).await;
    let prior_reboot_request = host_before_retry
        .status
        .last_reboot_requested
        .as_ref()
        .unwrap()
        .time;
    let redfish_checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_eq!(
        redfish_actions
            .iter()
            .filter(|action| matches!(
                action,
                RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
            ))
            .count(),
        1,
        "expected one provisioning boot retry, got: {redfish_actions:?}"
    );
    assert!(
        redfish_actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::Power(libredfish::SystemPowerControl::ForceOff)
        )),
        "provisioning retries must not power the host off: {redfish_actions:?}"
    );

    let host_after_retry = load_test_host(&env, &mh).await;
    assert_eq!(
        host_after_retry.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        }
    );
    assert_eq!(
        host_after_retry.current_version(),
        host_before_retry.current_version(),
        "retrying must not reset the budget derived from Ready entry time"
    );
    assert!(
        host_after_retry
            .status
            .last_reboot_requested
            .as_ref()
            .unwrap()
            .time
            > prior_reboot_request
    );
    assert!(
        host_after_retry
            .status
            .last_reboot_requested
            .as_ref()
            .unwrap()
            .restart_verified
            .is_none(),
        "the provisioning retry must not arm generic restart verification"
    );
    assert!(matches!(
        host_after_retry.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.starts_with("Waiting for instance provisioning boot.")
    ));

    let redfish_checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert!(
        redfish_actions
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::Power(_))),
        "a fresh retry timestamp must prevent another power action, got: {redfish_actions:?}"
    );

    // Exercise a failure before the lower Redfish helper can queue its reboot timestamp.
    // Removing the live address makes client creation fail before any power action is attempted.
    let successful_reboot_request = host_after_retry
        .status
        .last_reboot_requested
        .as_ref()
        .unwrap()
        .time;
    update_time_params(
        &env.pool,
        &host_after_retry,
        7,
        Some(successful_reboot_request - Duration::minutes(2)),
    )
    .await;
    let bmc_address = host_after_retry
        .bmc_addr()
        .expect("fixture host should have a BMC address")
        .ip();
    let mut txn = env.db_txn().await;
    let host_before_failed_attempt = mh.host().db_machine(&mut txn).await;
    let prior_failed_attempt = host_before_failed_attempt
        .status
        .last_reboot_requested
        .as_ref()
        .unwrap()
        .time;
    let bmc_interface = db::machine_interface_address::find_by_address(txn.as_mut(), bmc_address)
        .await
        .unwrap()
        .expect("fixture BMC address should have an owner");
    assert_eq!(
        db::machine::update_restart_verification_status(
            &mh.host().id,
            *host_before_failed_attempt
                .status
                .last_reboot_requested
                .as_ref()
                .unwrap(),
            Some(false),
            0,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    assert!(
        db::machine_interface_address::delete_by_interface_and_address(
            txn.as_mut(),
            bmc_interface.id,
            bmc_address,
            bmc_interface.allocation_type,
        )
        .await
        .unwrap()
    );
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let host_after_failed_attempt = load_test_host(&env, &mh).await;
    let failed_attempt_recorded_at = host_after_failed_attempt
        .status
        .last_reboot_requested
        .as_ref()
        .unwrap()
        .time;
    assert!(failed_attempt_recorded_at > prior_failed_attempt);
    assert!(
        host_after_failed_attempt
            .status
            .last_reboot_requested
            .as_ref()
            .unwrap()
            .restart_verified
            .is_none(),
        "failed retry backoff must not restore stale restart verification"
    );
    assert!(matches!(
        host_after_failed_attempt.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.starts_with("Failed to retry instance provisioning boot:")
    ));

    env.run_machine_state_controller_iteration().await;
    let host_after_backoff = load_test_host(&env, &mh).await;
    assert_eq!(
        host_after_backoff
            .status
            .last_reboot_requested
            .as_ref()
            .unwrap()
            .time,
        failed_attempt_recorded_at,
        "an early Redfish failure must not retry on every controller iteration"
    );
    assert!(matches!(
        host_after_backoff.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.contains("Will attempt next reboot at")
    ));
}

/// Locked Supermicro reports a stale boot-order view until an unlock and
/// reboot. Periodic observation must therefore leave both Ready and its
/// verified status untouched instead of disrupting the host or publishing a
/// false result.
#[crate::sqlx_test]
async fn test_locked_supermicro_periodic_boot_interface_observation_is_skipped(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut supermicro_host_config = ManagedHostConfig::zero_dpu();
    supermicro_host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let managed_host = create_managed_host_with_config(&env, supermicro_host_config).await;
    set_host_hardware_vendor(&env, &managed_host, "Supermicro").await;
    let host_before = backdate_boot_interface_observation(&env, &managed_host).await;
    let desired_before = host_before
        .config
        .desired_boot_interface
        .as_ref()
        .expect("fixture should have desired boot intent")
        .clone();
    let observation_before = host_before.status.boot_interface_status_observation.clone();
    let platform_action_count_before = env.redfish_sim.platform_actions().len();
    let redfish_checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host_after = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(host_after.current_state(), &ManagedHostState::Ready);
    assert_eq!(host_after.current_version(), host_before.current_version());
    let desired_after = host_after
        .config
        .desired_boot_interface
        .as_ref()
        .expect("skipped observation must retain desired boot intent");
    assert_eq!(desired_after.version, desired_before.version);
    assert_eq!(desired_after.value, desired_before.value);
    assert_eq!(
        host_after.status.boot_interface_status_observation,
        observation_before
    );

    let redfish_actions = env
        .redfish_sim
        .actions_since(&redfish_checkpoint)
        .all_hosts();
    assert_no_boot_interface_observation(
        &redfish_actions,
        &env.redfish_sim.platform_actions()[platform_action_count_before..],
    );
}

/// Hosts whose lifecycle profile intentionally leaves lockdown disabled still
/// take the already-correct fast path. LockHost has no policy restoration to
/// perform for them, but it still re-observes the exact target before marking
/// the desired version verified.
#[crate::sqlx_test]
async fn test_ready_boot_config_disable_lockdown_skips_unneeded_cleanup(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut expected_machine_data = ExpectedMachineData::default();
    expected_machine_data
        .host_lifecycle_profile
        .disable_lockdown = Some(true);
    let mh = create_managed_host_with_config(
        &env,
        ManagedHostConfig::zero_dpu().with_expected_machine_data(expected_machine_data),
    )
    .await;
    let pending = set_pending_boot_interface(&env, &mh).await;

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    let client_calls_after_preflight = env.redfish_sim.create_client_calls().len();

    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.id,
        2,
        ManagedHostState::Ready,
    )
    .await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.status
            .boot_interface_status_observation
            .as_ref()
            .map(|observation| observation.config_version),
        Some(pending.version),
    );

    assert_eq!(
        env.redfish_sim.create_client_calls().len(),
        client_calls_after_preflight + 1,
        "LockHost should reconnect only for the final exact-target observation"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "an already-correct host should not have lockdown changed"
    );
    let history = mh.host().parsed_history(None).await;
    assert!(
        !history.iter().any(|state| matches!(
            state,
            ManagedHostState::BootConfiguring {
                boot_config_state: ReadyBootConfigState::UnlockHost { .. },
                ..
            }
        )),
        "an already-correct host must not enter the unlock choreography: {history:#?}"
    );
}

/// A machine-level failure is more fundamental than boot convergence. Once it
/// has been durably captured on a host whose profile has no lockdown cleanup
/// barrier, it must remain reportable even without Redfish access.
#[crate::sqlx_test]
async fn test_ready_boot_config_machine_failure_does_not_wait_for_redfish(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mut expected_machine_data = ExpectedMachineData::default();
    expected_machine_data
        .host_lifecycle_profile
        .disable_lockdown = Some(true);
    let mh = create_managed_host_with_config(
        &env,
        ManagedHostConfig::zero_dpu().with_expected_machine_data(expected_machine_data),
    )
    .await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let details = FailureDetails {
        cause: FailureCause::Discovery {
            err: "host BMC became unavailable".to_string(),
        },
        failed_at: Utc::now(),
        source: FailureSource::StateMachine,
    };
    let locking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value,
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: Some(ReadyBootConfigPostLockAction::Machine {
                machine_id: mh.host().id.into(),
                details: details.clone(),
            }),
            recovery: None,
        },
    };

    set_host_controller_state_stuck_in(&env, mh.host().id, &locking, 0).await;
    let client_calls_before_failure = env.redfish_sim.create_client_calls().len();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::Failed {
            details,
            machine_id: mh.host().id.into(),
            retry_count: 0,
        }
    );
    assert_eq!(
        env.redfish_sim.create_client_calls().len(),
        client_calls_before_failure,
        "machine failure must transition without opening a Redfish client"
    );
}

/// `LockHost` is a durable restart boundary. The resumed invocation must
/// restore lockdown before directly re-reading the captured target.
#[crate::sqlx_test]
async fn test_ready_boot_config_lock_host_is_restart_safe(pool: sqlx::PgPool) {
    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: true,
    });
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let expected_mac = pending.value.mac_address().to_string();
    let locking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: None,
            recovery: recovery.clone(),
        },
    };

    set_host_controller_state_stuck_in(&env, mh.host().id, &locking, 0).await;
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
    let observation = host
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("resumed LockHost should publish a direct verification");
    assert_eq!(observation.config_version, pending.version);
    assert!(!observation.assumed);

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions.iter().any(|action| matches!(
            action,
            RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
                if boot_interface_mac == &expected_mac
        )),
        "resumed LockHost must directly observe its captured target after lockdown: {actions:?}"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "resumed LockHost must restore lockdown before verification"
    );
}

/// LockHost is a fail-closed cleanup boundary. Losing the BMC interface mapping
/// must keep the host parked there instead of propagating an error that could
/// let later failure handling bypass lockdown restoration.
#[crate::sqlx_test]
async fn test_ready_boot_config_lock_host_waits_for_redfish_access(pool: sqlx::PgPool) {
    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: true,
    });
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let locking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value,
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: None,
            recovery: recovery.clone(),
        },
    };

    set_host_controller_state_stuck_in(&env, mh.host().id, &locking, 0).await;
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    let bmc_ip = host
        .bmc_addr()
        .expect("fixture host has a BMC address")
        .ip();
    sqlx::query("DELETE FROM machine_interface_addresses WHERE address = $1::inet")
        .bind(bmc_ip)
        .execute(txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &locking,
        "cleanup must wait in LockHost until Redfish access is restored"
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version),
        "a connectivity failure must not publish verification"
    );
}

/// Set the exact identity used to authorize Ready full-lockdown recovery.
async fn set_ready_lockdown_platform(
    env: &TestEnv,
    mh: &TestManagedHost,
    vendor: Option<bmc_vendor::BMCVendor>,
    model: Option<&str>,
) {
    let mut txn = env.db_txn().await;
    let bmc_ip = mh.host().bmc_ip(&mut txn).await.unwrap();
    let endpoint = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![bmc_ip])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let mut report = endpoint.report;
    report.vendor = vendor;
    report.model = model.map(str::to_owned);
    assert_eq!(
        db::explored_endpoints::try_update(
            bmc_ip,
            endpoint.report_version,
            &report,
            endpoint.waiting_for_explorer_refresh,
            txn.as_mut(),
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();
}

/// An upgraded reader must not write the new variant before rollout opt-in.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_disabled_keeps_legacy_state(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    assert!(
        !env.config
            .machine_state_controller
            .full_lockdown_recovery_enabled
    );
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    set_ready_lockdown_platform(
        &env,
        &mh,
        Some(bmc_vendor::BMCVendor::LenovoAMI),
        Some("HG635N_V2"),
    )
    .await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let state = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 1,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: Some(ReadyBootConfigPostLockAction::ReturnToPrepare),
            recovery: Some(ReadyBootLockdownRecovery {
                started_at: Utc::now(),
                full_policy_required: false,
            }),
        },
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &state, 0).await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    env.redfish_sim.set_lockdown_bmc_applies(false);
    let checkpoint = env.redfish_sim.timepoint();
    for _ in 0..2 {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &state);
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
        assert!(matches!(host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Error { err, .. })
                if err.contains("Full-lockdown recovery is disabled")
        ));
    }
    assert!(
        env.redfish_sim
            .actions_since(&checkpoint)
            .all_hosts()
            .is_empty()
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|s| *s == libredfish::EnabledDisabled::Disabled)
    );
}

/// Unsupported identity must block both new entries and already-persisted effects.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_rejects_unsupported_platform(pool: sqlx::PgPool) {
    let mut config = get_config();
    config
        .machine_state_controller
        .full_lockdown_recovery_enabled = true;
    let env =
        create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let replacement = set_pending_boot_interface(&env, &mh).await;
    for (scenario, vendor, model) in [
        (
            "different Lenovo restart semantics",
            Some(bmc_vendor::BMCVendor::Lenovo),
            Some("SR650 V4"),
        ),
        (
            "matching vendor only",
            Some(bmc_vendor::BMCVendor::LenovoAMI),
            Some("different model"),
        ),
        (
            "matching model only",
            Some(bmc_vendor::BMCVendor::Lenovo),
            Some("HG635N_V2"),
        ),
        (
            "XCC model with the GB300 vendor",
            Some(bmc_vendor::BMCVendor::LenovoAMI),
            Some("ThinkSystem SR680a V3"),
        ),
        ("missing identity", None, None),
        ("missing endpoint", None, None),
    ] {
        if scenario == "missing endpoint" {
            let mut txn = env.db_txn().await;
            let bmc_ip = mh.host().bmc_ip(&mut txn).await.unwrap();
            sqlx::query("DELETE FROM explored_endpoints WHERE address = $1")
                .bind(bmc_ip)
                .execute(txn.as_mut())
                .await
                .unwrap();
            txn.commit().await.unwrap();
        } else {
            set_ready_lockdown_platform(&env, &mh, vendor, model).await;
        }
        for stage in [
            None,
            Some(ReadyBootLockdownStage::SetPolicy),
            Some(ReadyBootLockdownStage::Reboot),
        ] {
            let recovery = Some(ReadyBootLockdownRecovery {
                started_at: Utc::now(),
                full_policy_required: stage.is_some(),
            });
            let post_lock_action = Some(ReadyBootConfigPostLockAction::Convergence {
                failure: "original failure".to_string(),
            });
            let persisted = stage.is_some();
            let state = ManagedHostState::BootConfiguring {
                desired_version: pending.version,
                desired_boot_interface: pending.value.clone(),
                post_lock_verification_retry_count: 1,
                boot_config_state: match stage {
                    Some(stage) => ReadyBootConfigState::RestoreFullLockdown {
                        post_lock_action,
                        stage,
                        recovery,
                    },
                    None => ReadyBootConfigState::LockHost {
                        post_lock_action,
                        recovery,
                    },
                },
            };
            set_host_controller_state_stuck_in(&env, mh.host().id, &state, 0).await;
            env.redfish_sim
                .set_lockdown(libredfish::EnabledDisabled::Disabled);
            env.redfish_sim.set_lockdown_bmc_applies(false);
            let checkpoint = env.redfish_sim.timepoint();
            let client_calls = env.redfish_sim.create_client_calls().len();
            env.run_machine_state_controller_iteration().await;
            let host = mh.host().db_machine(&env.pool).await;
            assert_eq!(host.current_state(), &state, "{scenario}");
            assert_eq!(
                host.pending_boot_interface_config_version(),
                Some(replacement.version)
            );
            assert!(
                matches!(host.controller_state_outcome.as_ref(),
                    Some(PersistentStateHandlerOutcome::Error { err, .. })
                        if err.contains("platform is unknown or unsupported")
                ),
                "{scenario}: {:?}",
                host.controller_state_outcome
            );
            assert!(
                env.redfish_sim
                    .actions_since(&checkpoint)
                    .all_hosts()
                    .is_empty(),
                "{scenario}"
            );
            assert!(
                env.redfish_sim
                    .lockdown_states()
                    .iter()
                    .all(|s| *s == libredfish::EnabledDisabled::Disabled),
                "{scenario}"
            );
            if persisted {
                assert_eq!(
                    env.redfish_sim.create_client_calls().len(),
                    client_calls,
                    "{scenario}"
                );
            }
        }
    }
}

/// A successful Redfish write is not sufficient evidence that lockdown was
/// actually restored. Keep the desired version pending in LockHost until a
/// direct status read confirms the policy.
#[crate::sqlx_test]
async fn test_ready_boot_config_waits_for_observed_lockdown_before_verifying(pool: sqlx::PgPool) {
    ready_boot_config_waits_for_observed_lockdown_before_verifying(
        pool,
        bmc_vendor::BMCVendor::LenovoAMI,
        "HG635N_V2",
    )
    .await;
}

#[crate::sqlx_test]
async fn test_ready_boot_config_restores_full_lockdown_on_lenovo_xcc(pool: sqlx::PgPool) {
    ready_boot_config_waits_for_observed_lockdown_before_verifying(
        pool,
        bmc_vendor::BMCVendor::Lenovo,
        "ThinkSystem SR680a V3",
    )
    .await;
}

async fn ready_boot_config_waits_for_observed_lockdown_before_verifying(
    pool: sqlx::PgPool,
    vendor: bmc_vendor::BMCVendor,
    model: &str,
) {
    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: false,
    });
    let mut config = get_config();
    config
        .machine_state_controller
        .full_lockdown_recovery_enabled = true;
    let env =
        create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    set_ready_lockdown_platform(&env, &mh, Some(vendor), Some(model)).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;
    let locking = ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: None,
            recovery: recovery.clone(),
        },
    };

    set_host_controller_state_stuck_in(&env, mh.host().id, &locking, 0).await;
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    env.redfish_sim.set_lockdown_bmc_applies(false);
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let repair_state = |stage| ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::RestoreFullLockdown {
            post_lock_action: None,
            stage,
            recovery: recovery.clone().map(|mut progress| {
                progress.full_policy_required = true;
                progress
            }),
        },
    };
    assert_eq!(
        host.current_state(),
        &repair_state(ReadyBootLockdownStage::SetPolicy)
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version),
        "an unobserved lockdown write must not publish verification"
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
        "final boot inspection must wait until lockdown is observed: {actions:?}"
    );
    // Each side effect has its own persisted boundary. Ordinary polling must
    // neither restage BIOS nor issue repeated restarts.
    for stage in [
        ReadyBootLockdownStage::Reboot,
        ReadyBootLockdownStage::WaitForUefiBoot,
    ] {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &repair_state(stage));
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
    }
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &repair_state(ReadyBootLockdownStage::WaitForUefiBoot)
    );
    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &repair_state(ReadyBootLockdownStage::WaitForUefiBoot),
        60,
    )
    .await;
    env.run_machine_state_controller_iteration().await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    for _ in 0..2 {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &repair_state(ReadyBootLockdownStage::PollStatus)
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
    }
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(
                action,
                RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
            ))
            .count(),
        1,
        "full policy repair must reboot once, never in its status poll: {actions:?}"
    );
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    let mut restored = locking;
    if let ManagedHostState::BootConfiguring {
        boot_config_state:
            ReadyBootConfigState::LockHost {
                recovery: Some(progress),
                ..
            },
        ..
    } = &mut restored
    {
        progress.full_policy_required = true;
    }
    assert_eq!(host.current_state(), &restored);
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version)
    );
    // LockHost still owns final boot-target verification after security recovery.
}

/// Legacy recovery rows inherit their original age. Expiry is enforced before
/// any Redfish call and survives a new desired target or externally repaired policy.
#[crate::sqlx_test]
async fn test_ready_boot_lockdown_deadline_parks_without_effects(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let replacement = set_pending_boot_interface(&env, &mh).await;
    let action = Some(ReadyBootConfigPostLockAction::Convergence {
        failure: "original convergence failure".to_string(),
    });
    let mut states = vec![ReadyBootConfigState::LockHost {
        post_lock_action: action.clone(),
        recovery: None,
    }];
    states.extend(
        [
            ReadyBootLockdownStage::SetPolicy,
            ReadyBootLockdownStage::Reboot,
            ReadyBootLockdownStage::WaitForUefiBoot,
            ReadyBootLockdownStage::PollStatus,
        ]
        .map(|stage| ReadyBootConfigState::RestoreFullLockdown {
            post_lock_action: action.clone(),
            stage,
            recovery: None,
        }),
    );
    for boot_config_state in states {
        let mut expected = ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value.clone(),
            post_lock_verification_retry_count: 1,
            boot_config_state,
        };
        set_host_controller_state_stuck_in(&env, mh.host().id, &expected, 91).await;
        let started_at = mh
            .host()
            .db_machine(&env.pool)
            .await
            .state
            .version
            .timestamp();
        env.redfish_sim
            .set_lockdown(libredfish::EnabledDisabled::Disabled);
        let client_calls = env.redfish_sim.create_client_calls().len();
        let checkpoint = env.redfish_sim.timepoint();

        // Initialization is a persisted boundary with no external effects.
        env.run_machine_state_controller_iteration().await;
        if let ManagedHostState::BootConfiguring {
            boot_config_state, ..
        } = &mut expected
        {
            let strict = matches!(
                boot_config_state,
                ReadyBootConfigState::RestoreFullLockdown { .. }
            );
            match boot_config_state {
                ReadyBootConfigState::LockHost { recovery, .. }
                | ReadyBootConfigState::RestoreFullLockdown { recovery, .. } => {
                    *recovery = Some(ReadyBootLockdownRecovery {
                        started_at,
                        full_policy_required: strict,
                    });
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(
            mh.host().db_machine(&env.pool).await.current_state(),
            &expected
        );
        for _ in 0..2 {
            // Recreate the handler to ensure the budget comes from persisted state.
            let handler = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
                .hardware_models(env.config.get_firmware_config())
                .reachability_params(env.reachability_params)
                .attestation_enabled(env.attestation_enabled)
                .dpu_enable_secure_boot(env.config.dpu_config.dpu_enable_secure_boot)
                .power_options_config(env.config.power_manager_options.clone().into())
                .build();
            env.override_machine_state_controller_handler(handler).await;
            env.run_machine_state_controller_iteration().await;
            let host = mh.host().db_machine(&env.pool).await;
            assert_eq!(host.current_state(), &expected);
            assert_eq!(
                host.pending_boot_interface_config_version(),
                Some(replacement.version)
            );
            assert!(matches!(
                host.controller_state_outcome.as_ref(),
                Some(PersistentStateHandlerOutcome::Error { err, .. })
                    if err.contains("manual intervention required") && err.contains("5400 second budget")
            ));
            // Even external repair must not silently re-arm an expired budget.
            env.redfish_sim
                .set_lockdown(libredfish::EnabledDisabled::Enabled);
        }
        assert_eq!(env.redfish_sim.create_client_calls().len(), client_calls);
        assert!(
            env.redfish_sim
                .actions_since(&checkpoint)
                .all_hosts()
                .is_empty()
        );
    }
}

/// Creates a Supermicro host with a pending boot target whose `SysLockdown`
/// restoration leaves lockdown partial.
async fn create_supermicro_partial_lockdown_host(
    env: &TestEnv,
) -> (
    TestManagedHost,
    config_version::Versioned<MachineBootInterfaceTarget>,
) {
    let mut host_config = ManagedHostConfig::zero_dpu();
    host_config.vendor = Some(bmc_vendor::BMCVendor::Supermicro);
    let mh = create_managed_host_with_config(env, host_config).await;
    set_host_hardware_vendor(env, &mh, "Supermicro").await;
    let pending = set_pending_boot_interface(env, &mh).await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    env.redfish_sim.set_lockdown_bmc_applies(false);
    (mh, pending)
}

fn ready_boot_lock_host(
    pending: &config_version::Versioned<MachineBootInterfaceTarget>,
    started_at: chrono::DateTime<Utc>,
) -> ManagedHostState {
    ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::LockHost {
            post_lock_action: None,
            recovery: Some(ReadyBootLockdownRecovery {
                started_at,
                full_policy_required: false,
            }),
        },
    }
}

/// Temporary workaround for
/// https://github.com/dsx-ai-factory/infra-controller/issues/9331: Supermicro
/// host reset can leave runtime KCS elevated after `SysLockdown` is restored.
/// `LockHost` clears `SysLockdown`, then applies full lockdown inline without
/// the `RestoreFullLockdown` reboot that would elevate KCS again.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_lock_host_restores_full_lockdown_inline(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let (mh, pending) = create_supermicro_partial_lockdown_host(&env).await;
    let locking = ready_boot_lock_host(&pending, Utc::now());
    set_host_controller_state_stuck_in(&env, mh.host().id, &locking, 0).await;
    let checkpoint = env.redfish_sim.timepoint();

    // Full lockdown must not be attempted before `SysLockdown` is cleared.
    env.redfish_sim.fail_next_lockdown_bmc(
        libredfish::EnabledDisabled::Disabled,
        "SysLockdown write rejected",
    );
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &locking);
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version)
    );
    assert!(
        matches!(host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Error { err, .. })
                if err.contains("SysLockdown write rejected")
        ),
        "{:?}",
        host.controller_state_outcome
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|s| *s == libredfish::EnabledDisabled::Disabled)
    );

    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
    assert_eq!(host.pending_boot_interface_config_version(), None);
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|s| *s == libredfish::EnabledDisabled::Enabled)
    );
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::Power(_))),
        "inline Supermicro lockdown repair must not reboot the host: {actions:?}"
    );
}

/// Temporary workaround for
/// https://github.com/dsx-ai-factory/infra-controller/issues/9331: Supermicro
/// `LockHost` rows parked by an expired budget retry the inline repair, still
/// failing closed until full lockdown is observed.
#[crate::sqlx_test]
async fn test_supermicro_ready_boot_lock_host_recovers_after_budget_expiry(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let expired_at = Utc::now()
        - Duration::from_std(model::machine::slas::BOOT_CONFIGURING).unwrap()
        - Duration::minutes(1);
    let (mh, pending) = create_supermicro_partial_lockdown_host(&env).await;
    env.redfish_sim.set_lockdown_applies(false);

    let inline = ready_boot_lock_host(&pending, expired_at);
    set_host_controller_state_stuck_in(&env, mh.host().id, &inline, 0).await;
    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &inline);
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(pending.version)
    );
    assert!(
        matches!(host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Error { err, .. })
                if err.contains("lockdown remains partial")
        ),
        "{:?}",
        host.controller_state_outcome
    );

    env.redfish_sim.set_lockdown_applies(true);
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
    assert_eq!(host.pending_boot_interface_config_version(), None);
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|s| *s == libredfish::EnabledDisabled::Enabled)
    );
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::Power(_))),
        "expired Supermicro lockdown repair must not reboot the host: {actions:?}"
    );
}

/// A full-policy recovery cannot fall back to the unsupported-vendor shortcut
/// during its final LockHost check. A later successful read can still finish.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_requires_final_security_observation(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    for error in [
        libredfish::RedfishError::NotSupported("status disappeared".to_string()),
        libredfish::RedfishError::GenericError {
            error: "transient security read failure".to_string(),
        },
    ] {
        let pending = set_pending_boot_interface(&env, &mh).await;
        let state = ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value.clone(),
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::LockHost {
                post_lock_action: None,
                recovery: Some(ReadyBootLockdownRecovery {
                    started_at: Utc::now(),
                    full_policy_required: true,
                }),
            },
        };
        set_host_controller_state_stuck_in(&env, mh.host().id, &state, 0).await;
        env.redfish_sim.fail_next_lockdown_status(error);
        let checkpoint = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &state);
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
        assert!(matches!(host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Error { err, .. }) if err.contains("required full lockdown status")
        ));
        assert!(
            env.redfish_sim
                .actions_since(&checkpoint)
                .all_hosts()
                .is_empty()
        );

        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &ManagedHostState::Ready);
        assert_eq!(host.pending_boot_interface_config_version(), None);
    }
}

/// A skipped restart, failed power read, or rejected restart must retain the
/// persisted reboot boundary until a later iteration submits the restart.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_retries_unsubmitted_restart(pool: sqlx::PgPool) {
    use carbide_redfish::libredfish::{RedfishAuth, RedfishClientPool};

    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: true,
    });
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    // New entries are disabled by default, but supported persisted recovery must drain.
    assert!(
        !env.config
            .machine_state_controller
            .full_lockdown_recovery_enabled
    );
    set_ready_lockdown_platform(
        &env,
        &mh,
        Some(bmc_vendor::BMCVendor::LenovoAMI),
        Some("HG635N_V2"),
    )
    .await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let state = |stage| ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 0,
        boot_config_state: ReadyBootConfigState::RestoreFullLockdown {
            post_lock_action: None,
            stage,
            recovery: recovery.clone(),
        },
    };
    let host = mh.host().db_machine(&env.pool).await;
    let bmc_ip = host.bmc_addr().unwrap().ip().to_string();
    let client = env
        .redfish_sim
        .create_client(&bmc_ip, None, RedfishAuth::Anonymous, None)
        .await
        .unwrap();

    enum RestartBlocker {
        PoweredOff,
        PowerReadError,
        RestartPostError,
    }
    for (scenario, blocker) in [
        ("powered off", RestartBlocker::PoweredOff),
        ("power read error", RestartBlocker::PowerReadError),
        ("restart POST error", RestartBlocker::RestartPostError),
    ] {
        set_host_controller_state_stuck_in(
            &env,
            mh.host().id,
            &state(ReadyBootLockdownStage::Reboot),
            0,
        )
        .await;
        let expected_error = match blocker {
            RestartBlocker::PoweredOff => {
                client
                    .power(libredfish::SystemPowerControl::ForceOff)
                    .await
                    .unwrap();
                None
            }
            RestartBlocker::PowerReadError => {
                let error = "transient lockdown power read failure";
                env.redfish_sim.fail_next_power_state_read(error);
                Some(error)
            }
            RestartBlocker::RestartPostError => {
                assert_eq!(
                    client.get_power_state().await.unwrap(),
                    libredfish::PowerState::On
                );
                let error = "transient lockdown restart POST failure";
                env.redfish_sim
                    .fail_next_power_action(libredfish::SystemPowerControl::ForceRestart, error);
                Some(error)
            }
        };
        let previous_reboot = mh
            .host()
            .db_machine(&env.pool)
            .await
            .status
            .last_reboot_requested;
        let checkpoint = env.redfish_sim.timepoint();

        env.run_machine_state_controller_iteration().await;

        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &state(ReadyBootLockdownStage::Reboot),
            "{scenario}"
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
        assert_eq!(
            host.status.last_reboot_requested, previous_reboot,
            "{scenario}"
        );
        if let Some(expected_error) = expected_error {
            assert!(matches!(
                host.controller_state_outcome.as_ref(),
                Some(PersistentStateHandlerOutcome::Error { err, .. })
                    if err.contains(expected_error)
            ));
        } else {
            assert!(matches!(
                host.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Wait { .. })
            ));
        }
        let expected_actions = if matches!(blocker, RestartBlocker::RestartPostError) {
            vec![RedfishSimAction::PowerFailed(
                libredfish::SystemPowerControl::ForceRestart,
            )]
        } else {
            vec![]
        };
        assert_eq!(
            env.redfish_sim.actions_since(&checkpoint).all_hosts(),
            expected_actions,
            "{scenario}: no restart effect may be applied on the failed pass",
        );

        // Both errors are one-shot. A powered-off host recovers when power is
        // restored externally; the controller must still submit its restart.
        if matches!(blocker, RestartBlocker::PoweredOff) {
            client
                .power(libredfish::SystemPowerControl::On)
                .await
                .unwrap();
        }
        let checkpoint = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &state(ReadyBootLockdownStage::WaitForUefiBoot)
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(pending.version)
        );
        assert_ne!(host.status.last_reboot_requested, previous_reboot);
        let successful_reboot = host.status.last_reboot_requested;
        // Advancing the boot wait must not submit the already accepted restart again.
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &state(ReadyBootLockdownStage::PollStatus),
            "{scenario}"
        );
        assert_eq!(
            host.status.last_reboot_requested, successful_reboot,
            "{scenario}"
        );
        assert_eq!(
            env.redfish_sim.actions_since(&checkpoint).all_hosts(),
            vec![RedfishSimAction::Power(
                libredfish::SystemPowerControl::ForceRestart
            )],
            "{scenario}: retry must apply exactly one restart",
        );
    }
}

/// A failure first observed after staging lockdown must still complete the
/// outstanding restart and boot wait before the machine can enter Failed.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_captures_new_failure_without_skipping_restart(
    pool: sqlx::PgPool,
) {
    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: true,
    });
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    // New entries are disabled by default, but supported persisted recovery must drain.
    assert!(
        !env.config
            .machine_state_controller
            .full_lockdown_recovery_enabled
    );
    set_ready_lockdown_platform(
        &env,
        &mh,
        Some(bmc_vendor::BMCVendor::LenovoAMI),
        Some("HG635N_V2"),
    )
    .await;
    set_uefi_boot_wait(&env, Duration::minutes(1)).await;

    for (scenario, failure_stage) in [
        ("before restart", ReadyBootLockdownStage::Reboot),
        ("during boot wait", ReadyBootLockdownStage::WaitForUefiBoot),
        ("during policy poll", ReadyBootLockdownStage::PollStatus),
    ] {
        let mut txn = env.db_txn().await;
        db::machine::clear_failure_details(&mh.host().id.into(), &mut txn)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let pending = set_pending_boot_interface(&env, &mh).await;
        let details = FailureDetails {
            cause: FailureCause::Discovery {
                err: format!("host failed {scenario} during lockdown recovery"),
            },
            failed_at: Utc::now(),
            source: FailureSource::StateMachine,
        };
        let state = |stage, capture_failure: bool| ManagedHostState::BootConfiguring {
            desired_version: pending.version,
            desired_boot_interface: pending.value.clone(),
            post_lock_verification_retry_count: 1,
            boot_config_state: ReadyBootConfigState::RestoreFullLockdown {
                post_lock_action: capture_failure.then(|| ReadyBootConfigPostLockAction::Machine {
                    machine_id: mh.host().id.into(),
                    details: details.clone(),
                }),
                stage,
                recovery: recovery.clone(),
            },
        };
        set_host_controller_state_stuck_in(
            &env,
            mh.host().id,
            &state(ReadyBootLockdownStage::Reboot, false),
            0,
        )
        .await;
        // An already visible policy must not skip a persisted restart or boot wait.
        env.redfish_sim
            .set_lockdown(libredfish::EnabledDisabled::Enabled);
        let restart_checkpoint = env.redfish_sim.timepoint();
        if failure_stage != ReadyBootLockdownStage::Reboot {
            // The late-failure cases have actually submitted their restart.
            env.run_machine_state_controller_iteration().await;
            let host = mh.host().db_machine(&env.pool).await;
            assert_eq!(
                host.current_state(),
                &state(ReadyBootLockdownStage::WaitForUefiBoot, false),
                "{scenario}"
            );
        }
        if failure_stage == ReadyBootLockdownStage::PollStatus {
            set_host_controller_state_stuck_in(
                &env,
                mh.host().id,
                &state(ReadyBootLockdownStage::WaitForUefiBoot, false),
                2,
            )
            .await;
            env.run_machine_state_controller_iteration().await;
            // A false observation must preserve polling after the failure is captured.
            env.redfish_sim
                .set_lockdown(libredfish::EnabledDisabled::Disabled);
        }
        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        assert_eq!(
            host.current_state(),
            &state(failure_stage.clone(), false),
            "{scenario}"
        );
        let previous_reboot = host.status.last_reboot_requested;
        db::machine::update_failure_details(&host, &mut txn, details.clone())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let replacement = set_pending_boot_interface(&env, &mh).await;
        let failure_checkpoint = env.redfish_sim.timepoint();

        // First failure capture must retain the persisted stage, original target and retry count.
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &state(failure_stage.clone(), true),
            "{scenario}"
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(replacement.version)
        );
        assert_eq!(
            host.status.last_reboot_requested, previous_reboot,
            "{scenario}"
        );

        let wait_stage = if failure_stage == ReadyBootLockdownStage::Reboot {
            env.run_machine_state_controller_iteration().await;
            ReadyBootLockdownStage::WaitForUefiBoot
        } else {
            failure_stage.clone()
        };
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &state(wait_stage.clone(), true),
            "{scenario}"
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(replacement.version)
        );
        let wait_reason = if wait_stage == ReadyBootLockdownStage::WaitForUefiBoot {
            "Waiting for UEFI boot after full lockdown restoration"
        } else {
            "Waiting for full lockdown policy after reboot"
        };
        assert!(
            matches!(
                host.controller_state_outcome.as_ref(),
                Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains(wait_reason)
            ),
            "{scenario}: {:?}",
            host.controller_state_outcome
        );
        if failure_stage != ReadyBootLockdownStage::Reboot {
            assert_eq!(
                host.status.last_reboot_requested, previous_reboot,
                "{scenario}"
            );
            assert!(
                env.redfish_sim
                    .actions_since(&failure_checkpoint)
                    .all_hosts()
                    .is_empty(),
                "{scenario}: failure capture and polling must not replay actions"
            );
        }

        if wait_stage == ReadyBootLockdownStage::WaitForUefiBoot {
            set_host_controller_state_stuck_in(
                &env,
                mh.host().id,
                &state(ReadyBootLockdownStage::WaitForUefiBoot, true),
                2,
            )
            .await;
            env.run_machine_state_controller_iteration().await;
        }
        env.redfish_sim
            .set_lockdown(libredfish::EnabledDisabled::Enabled);
        // PollStatus -> LockHost -> deferred Failed, without another restart.
        for _ in 0..2 {
            env.run_machine_state_controller_iteration().await;
        }
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &ManagedHostState::Failed {
                details,
                machine_id: mh.host().id.into(),
                retry_count: 0,
            },
            "{scenario}"
        );
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(replacement.version)
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&restart_checkpoint)
                .all_hosts(),
            vec![RedfishSimAction::Power(
                libredfish::SystemPowerControl::ForceRestart
            ),],
            "{scenario}: exactly one accepted restart across the entire recovery"
        );
    }
}

/// A new operator target must not interrupt security cleanup or discard an
/// independent machine failure that has already been captured.
#[crate::sqlx_test]
async fn test_ready_boot_full_lockdown_preserves_failure_and_captured_target(pool: sqlx::PgPool) {
    let recovery = Some(ReadyBootLockdownRecovery {
        started_at: Utc::now(),
        full_policy_required: true,
    });
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    // New entries are disabled by default, but supported persisted recovery must drain.
    assert!(
        !env.config
            .machine_state_controller
            .full_lockdown_recovery_enabled
    );
    set_ready_lockdown_platform(
        &env,
        &mh,
        Some(bmc_vendor::BMCVendor::LenovoAMI),
        Some("HG635N_V2"),
    )
    .await;
    let pending = set_pending_boot_interface(&env, &mh).await;
    let details = FailureDetails {
        cause: FailureCause::Discovery {
            err: "independent host failure".to_string(),
        },
        failed_at: Utc::now(),
        source: FailureSource::StateMachine,
    };
    let state = |stage| ManagedHostState::BootConfiguring {
        desired_version: pending.version,
        desired_boot_interface: pending.value.clone(),
        post_lock_verification_retry_count: 1,
        boot_config_state: ReadyBootConfigState::RestoreFullLockdown {
            post_lock_action: Some(ReadyBootConfigPostLockAction::Machine {
                machine_id: mh.host().id.into(),
                details: details.clone(),
            }),
            stage,
            recovery: recovery.clone(),
        },
    };
    set_host_controller_state_stuck_in(
        &env,
        mh.host().id,
        &state(ReadyBootLockdownStage::SetPolicy),
        0,
    )
    .await;
    let mut txn = env.db_txn().await;
    let host = mh.host().db_machine(&mut txn).await;
    db::machine::update_failure_details(&host, &mut txn, details.clone())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let replacement = set_pending_boot_interface(&env, &mh).await;
    for stage in [
        ReadyBootLockdownStage::Reboot,
        ReadyBootLockdownStage::WaitForUefiBoot,
        ReadyBootLockdownStage::PollStatus,
    ] {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        assert_eq!(host.current_state(), &state(stage));
        assert_eq!(
            host.pending_boot_interface_config_version(),
            Some(replacement.version)
        );
    }
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::Failed {
            details,
            machine_id: mh.host().id.into(),
            retry_count: 0,
        }
    );
    assert_eq!(
        host.pending_boot_interface_config_version(),
        Some(replacement.version)
    );
}

/// Asserts that, within the recorded boot-order actions, `machine_setup` ran
/// before the `set_boot_order_dpu_first` reorder, and that BOTH targeted
/// `expected_mac` -- the resolved boot NIC. This is the ordering the recovery
/// depends on: re-enable `HttpDev1`, then reorder, both against the same NIC.
fn assert_machine_setup_precedes_reorder_for(
    actions: &[RedfishSimAction],
    expected_mac: MacAddress,
) {
    // `MachineSetup` records the target as `Option<String>` (setup can run
    // without one), while `SetBootOrderDpuFirst` always has a `String`.
    let expected = expected_mac.to_string();

    let machine_setup_idx = actions
        .iter()
        .position(|action| {
            matches!(
                action,
                RedfishSimAction::MachineSetup { boot_interface_mac, .. }
                    if boot_interface_mac.as_deref() == Some(expected.as_str())
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "expected a machine_setup targeting the boot NIC {expected_mac}, got: {actions:?}"
            )
        });

    let reorder_idx = actions
        .iter()
        .position(|action| {
            matches!(
                action,
                RedfishSimAction::SetBootOrderDpuFirst { boot_interface_mac }
                    if *boot_interface_mac == expected
            )
        })
        .unwrap_or_else(|| {
            panic!(
                "expected a set_boot_order_dpu_first targeting the boot NIC {expected_mac}, got: {actions:?}"
            )
        });

    assert!(
        machine_setup_idx < reorder_idx,
        "machine_setup (idx {machine_setup_idx}) must re-assert HttpDev1 before the reorder \
         (idx {reorder_idx}); actions: {actions:?}"
    );
}

/// The core of this enhancement: when the boot config is already in place,
/// SetBootOrder does not re-apply it. `is_bios_setup` and `is_boot_order_setup`
/// both pass, so it skips the `machine_setup` re-assert AND the boot-order set --
/// no redundant BIOS write, no reboot to apply one -- and goes straight to
/// verification. This is the case that wedged a real host: re-applying an
/// already-correct config committed a BIOS job that then collided with the
/// boot-order set on Dell (`SYS011`), and the flow looped there.
#[crate::sqlx_test]
async fn test_set_boot_order_skips_reapply_when_config_already_in_place(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    assert!(
        mh.dpu_ids.is_empty(),
        "zero-DPU fixture should produce no DPU machines"
    );
    let host_id = mh.id;

    // Default sim: the HTTP-boot device and the boot order both read configured.
    set_host_stuck_in_set_boot_order(&env, host_id).await;
    let redfish_timepoint = env.redfish_sim.timepoint();

    let recovered = drive_until_past_set_boot_order(&env, &mh, 15).await;
    assert!(
        recovered,
        "an already-configured host should advance past SetBootOrder"
    );

    // Nothing was re-applied: no re-assert, no reorder.
    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. })),
        "an already-configured host should not re-assert machine_setup at SetBootOrder, got: {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::SetBootOrderDpuFirst { .. })),
        "an already-configured host should not re-set the boot order at SetBootOrder, got: {actions:?}"
    );
}

/// When the HTTP-boot device is already configured but the boot order is not yet
/// set -- the first-time SetBootOrder case -- SetBootOrder sets the order without
/// re-asserting `machine_setup`, so there is no pending BIOS job for the
/// boot-order set to collide with.
#[crate::sqlx_test]
async fn test_set_boot_order_sets_order_without_reasserting_when_device_configured(
    pool: sqlx::PgPool,
) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;
    let boot_nic_mac = host_inband_nic_mac(&env, host_id).await;
    let expected_boot_nic_mac = boot_nic_mac.to_string();

    // Device configured (is_bios_setup true, the sim default), but the boot order
    // not yet set.
    env.redfish_sim.set_is_boot_order_setup(false);

    set_host_stuck_in_set_boot_order(&env, host_id).await;
    let redfish_timepoint = env.redfish_sim.timepoint();

    let recovered = drive_until_past_set_boot_order(&env, &mh, 15).await;
    assert!(
        recovered,
        "host should set the boot order and advance past SetBootOrder"
    );

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            RedfishSimAction::SetBootOrderDpuFirst { boot_interface_mac }
                if *boot_interface_mac == expected_boot_nic_mac
        )),
        "the boot order should be set for the boot NIC, got: {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. })),
        "the device is already configured, so machine_setup should not be re-asserted, got: {actions:?}"
    );
}

const TEST_BOOT_ORDER_JOB_ID: &str = "JID_BOOT_ORDER_SCHEDULING";

/// Runs one job state through the persisted boot-order scheduling phase and
/// returns the resulting boot-order state.
async fn run_wait_for_set_boot_order_job_scheduled(
    env: &TestEnv,
    mh: &TestManagedHost,
    job_state: libredfish::JobState,
    retry_count: u32,
) -> SetBootOrderInfo {
    env.redfish_sim
        .set_job_state_sequence(vec![job_state.clone()]);
    set_host_controller_state_stuck_in(
        env,
        mh.host().id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: Some(TEST_BOOT_ORDER_JOB_ID.to_string()),
                    set_boot_order_state: SetBootOrderState::WaitForSetBootOrderJobScheduled,
                    retry_count,
                }),
            },
        },
        0,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostInit {
        machine_state:
            MachineState::SetBootOrder {
                set_boot_order_info: Some(set_boot_order_info),
            },
    } = host.current_state()
    else {
        panic!(
            "{job_state:?}: expected HostInit/SetBootOrder, got: {:?}",
            host.current_state()
        );
    };
    set_boot_order_info.clone()
}

/// Boot-order scheduling follows the vendor job state, preserving job and retry
/// context, skipping redundant reboots, and retaining failure diagnostics.
#[crate::sqlx_test]
async fn test_wait_for_set_boot_order_job_scheduled_follows_job_state(pool: sqlx::PgPool) {
    const RETRY_COUNT: u32 = 2;

    struct Case {
        job_state: libredfish::JobState,
        expected_job_id: Option<&'static str>,
        expected_state: fn(&SetBootOrderState) -> bool,
    }

    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    let cases = [
        Case {
            job_state: libredfish::JobState::Scheduled,
            expected_job_id: Some(TEST_BOOT_ORDER_JOB_ID),
            expected_state: |state| matches!(state, SetBootOrderState::RebootHost),
        },
        Case {
            job_state: libredfish::JobState::Completed,
            expected_job_id: Some(TEST_BOOT_ORDER_JOB_ID),
            expected_state: |state| matches!(state, SetBootOrderState::CheckBootOrder),
        },
        Case {
            job_state: libredfish::JobState::Running,
            expected_job_id: Some(TEST_BOOT_ORDER_JOB_ID),
            expected_state: |state| {
                matches!(state, SetBootOrderState::WaitForSetBootOrderJobScheduled)
            },
        },
        Case {
            job_state: libredfish::JobState::ScheduledWithErrors,
            expected_job_id: None,
            expected_state: |state| {
                matches!(
                    state,
                    SetBootOrderState::HandleJobFailure {
                        power_state: PowerState::Off,
                        ..
                    }
                )
            },
        },
        Case {
            job_state: libredfish::JobState::CompletedWithErrors,
            expected_job_id: None,
            expected_state: |state| {
                matches!(
                    state,
                    SetBootOrderState::HandleJobFailure {
                        power_state: PowerState::Off,
                        ..
                    }
                )
            },
        },
        Case {
            job_state: libredfish::JobState::Failed,
            expected_job_id: None,
            expected_state: |state| {
                matches!(
                    state,
                    SetBootOrderState::HandleJobFailure {
                        power_state: PowerState::Off,
                        ..
                    }
                )
            },
        },
    ];

    // Each row replaces the persisted scheduling state and simulator job
    // response before running the controller against the same one-DPU host.
    for Case {
        job_state,
        expected_job_id,
        expected_state,
    } in cases
    {
        let job_state_diagnostic = format!("{job_state:?}");
        let is_completed_job = matches!(job_state, libredfish::JobState::Completed);
        let redfish_timepoint = env.redfish_sim.timepoint();
        let set_boot_order_info =
            run_wait_for_set_boot_order_job_scheduled(&env, &mh, job_state, RETRY_COUNT).await;

        assert_eq!(
            set_boot_order_info.set_boot_order_jid.as_deref(),
            expected_job_id,
            "{job_state_diagnostic}"
        );
        assert_eq!(
            set_boot_order_info.retry_count, RETRY_COUNT,
            "{job_state_diagnostic}"
        );
        assert!(
            expected_state(&set_boot_order_info.set_boot_order_state),
            "{job_state_diagnostic}: unexpected {:?}",
            set_boot_order_info.set_boot_order_state
        );

        if let SetBootOrderState::HandleJobFailure { failure, .. } =
            &set_boot_order_info.set_boot_order_state
        {
            assert!(
                failure.contains(TEST_BOOT_ORDER_JOB_ID),
                "{job_state_diagnostic}: missing job ID in failure: {failure}"
            );
            assert!(
                failure.contains(&job_state_diagnostic),
                "{job_state_diagnostic}: missing job state in failure: {failure}"
            );
        }

        if is_completed_job {
            let actions = env
                .redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts();
            assert!(
                actions.iter().all(|action| !matches!(
                    action,
                    RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
                )),
                "an already-completed boot-order job should not trigger another reboot, got: {actions:?}"
            );
        }
    }
}

/// The reboot that applies a boot-order job can independently revert a managed
/// BIOS setting. Final verification checks BIOS before order, routes back to
/// the shared job-aware stages, and carries the existing convergence budget.
#[crate::sqlx_test]
async fn test_check_boot_order_repairs_bios_drift_after_order_reboot(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);
    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::CheckBootOrder,
                    retry_count: 2,
                }),
            },
        },
        1,
    )
    .await;

    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 3 },
            }
        ),
        "post-order BIOS drift should carry the convergence budget into shared BIOS repair, got: {:?}",
        host.current_state()
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::IsBootOrderSetup { .. })),
        "BIOS drift should short-circuit final boot-order verification, got: {actions:?}"
    );
}

/// Repeated BIOS drift across boot-order reboots consumes the carried budget
/// instead of cycling indefinitely through machine_setup and another reboot.
#[crate::sqlx_test]
async fn test_check_boot_order_bios_drift_exhausts_convergence_budget(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::CheckBootOrder,
                    retry_count: 3,
                }),
            },
        },
        1,
    )
    .await;

    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::Failed {
                details: FailureDetails {
                    cause: FailureCause::BiosSetupFailed { .. },
                    source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
                    ..
                },
                ..
            }
        ),
        "expected repeated cross-phase drift to exhaust into Failed, got: {:?}",
        host.current_state()
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::MachineSetup { .. })),
        "an exhausted convergence budget must not issue another BIOS write, got: {actions:?}"
    );
}

/// Boot-order verification uses the same configured convergence budget as
/// BIOS recovery, then remains able to observe an operator's repair while
/// parked at that limit.
#[crate::sqlx_test]
async fn test_check_boot_order_respects_configured_convergence_budget(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.machine_state_controller.max_bios_config_retries = 1;
    let env =
        create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::CheckBootOrder,
                    retry_count: 1,
                }),
            },
        },
        31,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::SetBootOrder {
                        set_boot_order_info: Some(SetBootOrderInfo {
                            set_boot_order_state: SetBootOrderState::CheckBootOrder,
                            retry_count: 1,
                            ..
                        }),
                    },
                }
            ),
            "an exhausted configured budget must not advance to another boot-order attempt, got: {:?}",
            host.current_state()
        );
        assert!(
            matches!(
                host.controller_state_outcome.as_ref(),
                Some(PersistentStateHandlerOutcome::Error { err, .. })
                    if err.contains("manual intervention required")
                        && err.contains("max_retries: 1")
            ),
            "expected boot-order exhaustion to report the configured limit, got: {:?}",
            host.controller_state_outcome
        );
    }

    env.redfish_sim.set_is_boot_order_setup(true);
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::Measuring {
                    measuring_state: MeasuringState::WaitingForMeasurements,
                },
            }
        ),
        "a manually repaired boot order should complete from the parked verification state, got: {:?}",
        host.current_state()
    );
}

/// A configured budget above the historical fixed ceiling permits the shared
/// boot-config flow to spend the additional retries.
#[crate::sqlx_test]
async fn test_check_boot_order_allows_configured_budget_above_legacy_limit(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.machine_state_controller.max_bios_config_retries = 5;
    let env =
        create_zero_dpu_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::SetBootOrder {
                set_boot_order_info: Some(SetBootOrderInfo {
                    set_boot_order_jid: None,
                    set_boot_order_state: SetBootOrderState::CheckBootOrder,
                    retry_count: 3,
                }),
            },
        },
        31,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::SetBootOrder {
                    set_boot_order_info: Some(SetBootOrderInfo {
                        set_boot_order_state: SetBootOrderState::SetBootOrder,
                        retry_count: 4,
                        ..
                    }),
                },
            }
        ),
        "a configured budget above three should permit another boot-order attempt, got: {:?}",
        host.current_state()
    );
}

/// If the HTTP-boot device reverts after inspection but before SetBootOrder,
/// the order actuator routes back through the shared BIOS driver. In
/// particular, a Dell-style job returned by machine_setup is persisted and
/// completed before the order write.
#[crate::sqlx_test]
async fn test_set_boot_order_routes_reverted_bios_through_shared_job_flow(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;
    let boot_nic_mac = host_inband_nic_mac(&env, host_id).await;

    // Model the HTTP-boot device reverted: the config verify fails until a
    // machine_setup re-assert restores it, and the boot order reads unconfigured
    // while the device is gone.
    env.redfish_sim.set_is_bios_setup(false);
    env.redfish_sim.set_is_boot_order_setup(false);
    // SetBootOrder is reached only after HostInit has opened lockdown for BIOS
    // writes; model that precondition when planting this synthetic state.
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);
    env.redfish_sim
        .set_machine_setup_bios_job_id(Some("JID_LATE_BOOT_DRIFT".to_string()));
    env.redfish_sim.set_job_state_sequence(vec![
        libredfish::JobState::Scheduled,
        libredfish::JobState::Completed,
    ]);

    set_host_stuck_in_set_boot_order(&env, host_id).await;
    let redfish_timepoint = env.redfish_sim.timepoint();

    // First pass only detects the late drift and moves back to the shared BIOS
    // stage. It must not issue either BIOS write from the order actuator.
    env.run_machine_state_controller_iteration().await;
    let first_pass = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        first_pass
            .iter()
            .all(|a| !matches!(a, RedfishSimAction::MachineSetup { .. })),
        "SetBootOrder should delegate late BIOS drift to the shared driver, got: {first_pass:?}"
    );
    assert!(
        !first_pass
            .iter()
            .any(|a| matches!(a, RedfishSimAction::SetBootOrderDpuFirst { .. })),
        "the boot order must not be set in the same pass as the re-assert (shared BIOS job), got: {first_pass:?}"
    );

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 1 },
                }
            ),
            "late BIOS drift should return to shared configuration, got: {:?}",
            host.current_state()
        );
    }

    // The shared driver persists the returned job instead of discarding it and
    // rebooting immediately.
    env.run_machine_state_controller_iteration().await;
    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForBiosJob {
                        bios_config_info: BiosConfigInfo {
                            bios_job_id: Some(job_id),
                            retry_count: 1,
                            ..
                        },
                    },
                } if job_id == "JID_LATE_BOOT_DRIFT"
            ),
            "the late-drift BIOS job should be persisted, got: {:?}",
            host.current_state()
        );
    }

    // Model the BIOS job applying the restored device.
    env.redfish_sim.set_is_bios_setup(true);

    // With the device restored, the host sets the boot order and advances.
    let recovered = drive_until_past_set_boot_order(&env, &mh, 15).await;
    assert!(
        recovered,
        "host should recover past SetBootOrder once the HTTP-boot device is restored"
    );

    // Across the recovery, the re-assert targeting the boot NIC preceded the reorder.
    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert_machine_setup_precedes_reorder_for(&actions, boot_nic_mac);
}

/// Hosts persisted in the legacy HTTP-device wait state migrate to the shared
/// BIOS driver when their wait expires. The existing retry count becomes the
/// shared convergence budget, and an exhausted budget still stops for manual
/// intervention.
#[crate::sqlx_test]
async fn test_legacy_http_boot_wait_migrates_to_shared_bios_repair(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;

    // The device stays reverted throughout: every verify reads false.
    env.redfish_sim.set_is_bios_setup(false);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    let stuck_waiting = |retry_count: u32| ManagedHostState::HostInit {
        machine_state: MachineState::SetBootOrder {
            set_boot_order_info: Some(SetBootOrderInfo {
                set_boot_order_jid: None,
                set_boot_order_state: SetBootOrderState::WaitForHttpBootDeviceApplied,
                retry_count,
            }),
        },
    };

    // Plant the host mid-wait with the window already expired (backdated past
    // the 10-minute apply window). Pass 1 migrates its persisted state; pass 2
    // runs machine_setup through the common BIOS driver; pass 3 restarts the host.
    set_host_controller_state_stuck_in(&env, host_id, &stuck_waiting(0), 11).await;
    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, RedfishSimAction::MachineSetup { .. }))
            .count(),
        1,
        "an expired wait window should produce exactly one fresh re-assert, got: {actions:?}"
    );
    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::PollingBiosSetup { retry_count: 1 },
                }
            ),
            "the legacy wait should carry its retry count into shared BIOS polling, got: {:?}",
            host.current_state()
        );
    }

    // Budget exhausted: the same expired window with the retry budget spent
    // must not re-assert again -- the host stays parked for an operator.
    set_host_controller_state_stuck_in(&env, host_id, &stuck_waiting(3), 11).await;
    let checkpoint = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration().await;
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. })),
        "an exhausted retry budget must not re-assert the device again, got: {actions:?}"
    );
    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::SetBootOrder {
                        set_boot_order_info: Some(SetBootOrderInfo {
                            set_boot_order_state: SetBootOrderState::WaitForHttpBootDeviceApplied,
                            ..
                        }),
                    },
                }
            ),
            "the capped host should stay parked awaiting manual intervention, got: {:?}",
            host.current_state()
        );
    }
}

/// A host that cannot return from a validation reboot because its boot config
/// reverted (the boot NIC dropped off the BMC's inventory during POST, so the
/// BIOS reset the HTTP-boot device) gets repaired in place: validation unlocks
/// the BMC, re-drives the boot-order flow (re-assert, reboot to apply,
/// reorder, verify), re-locks, and resumes validation from its reboot step --
/// instead of pacing reboots that can never succeed.
#[crate::sqlx_test]
async fn test_machine_validation_repairs_reverted_boot_config(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;
    let boot_nic_mac = host_inband_nic_mac(&env, host_id).await;

    // The validation reboot's POST reverted the boot config, and HostInit
    // enabled lockdown before validation reached this point: BIOS writes
    // bounce off the BMC until it is unlocked.
    env.redfish_sim.set_is_bios_setup(false);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);
    env.redfish_sim
        .set_machine_setup_bios_job_id(Some("JID_VALIDATION_BOOT_REPAIR".to_string()));
    env.redfish_sim.set_job_state_sequence(vec![
        libredfish::JobState::Scheduled,
        libredfish::JobState::Completed,
    ]);

    // Park the host mid-validation, waiting on a reboot that cannot land
    // (the state is newer than the host's last reported boot).
    let validation_id = MachineValidationId::new();
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::MachineValidating {
                    context: "Discovery".to_string(),
                    id: validation_id,
                    completed: 1,
                    total: 1,
                    is_enabled: true,
                },
            },
        },
        0,
    )
    .await;

    let checkpoint = env.redfish_sim.timepoint();

    // Detection through re-assert: the flow notices the reverted config,
    // unlocks the BMC, and re-asserts the HTTP-boot device.
    for _ in 0..6 {
        env.run_machine_state_controller_iteration().await;
        if env
            .redfish_sim
            .actions_since(&checkpoint)
            .all_hosts()
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. }))
        {
            break;
        }
    }
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. })),
        "validation boot repair should re-assert the reverted HTTP boot device, got: {actions:?}"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .contains(&libredfish::EnabledDisabled::Disabled),
        "boot repair should unlock the BMC before writing BIOS settings"
    );
    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::Validation {
                    validation_state: ValidationState::MachineValidation {
                        machine_validation: MachineValidatingState::WaitingForBootBiosJob {
                            validation_id: current_validation_id,
                            bios_config_info: BiosConfigInfo {
                                bios_job_id: Some(job_id),
                                ..
                            },
                        },
                    },
                } if *current_validation_id == validation_id
                    && job_id == "JID_VALIDATION_BOOT_REPAIR"
            ),
            "validation should preserve the BIOS job before rebooting, got: {:?}",
            host.current_state()
        );
    }

    // The repair reboot applies the re-asserted device.
    env.redfish_sim.set_is_bios_setup(true);

    // The repair completes (reorder + verify), re-locks the BMC, and resumes
    // validation from its reboot step.
    let mut resumed = false;
    for _ in 0..20 {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::RebootHost {
                        validation_id: current_validation_id,
                    },
                },
            } if *current_validation_id == validation_id
        ) {
            resumed = true;
            break;
        }
    }
    assert!(
        resumed,
        "the repaired host should resume validation from its reboot step"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|l| *l == libredfish::EnabledDisabled::Enabled),
        "boot repair should re-lock the BMC once the boot config is repaired"
    );

    // Across the repair, the re-assert targeting the boot NIC preceded the reorder.
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert_machine_setup_precedes_reorder_for(&actions, boot_nic_mac);
}

/// Boot-order-only drift (the HTTP boot device is still configured, but its
/// priority changed) is detected while validation waits for a reboot. The
/// repair restores only the order, re-locks the BMC, and resumes validation.
#[crate::sqlx_test]
async fn test_machine_validation_repairs_drifted_boot_order(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_id = mh.host().id;
    let boot_nic_mac = host_inband_nic_mac(&env, host_id).await;
    let expected_boot_nic_mac = boot_nic_mac.to_string();

    // The HTTP boot device is intact; only the order drifted. Set the BIOS
    // status explicitly so this regression does not rely on simulator defaults.
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Enabled);

    let validation_id = MachineValidationId::new();
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::MachineValidating {
                    context: "Discovery".to_string(),
                    id: validation_id,
                    completed: 1,
                    total: 1,
                    is_enabled: true,
                },
            },
        },
        0,
    )
    .await;

    let checkpoint = env.redfish_sim.timepoint();

    let mut unlocked = false;
    let mut resumed = false;
    for _ in 0..20 {
        env.run_machine_state_controller_iteration().await;
        unlocked |= env
            .redfish_sim
            .lockdown_states()
            .contains(&libredfish::EnabledDisabled::Disabled);
        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::RebootHost {
                        validation_id: current_validation_id,
                    },
                },
            } if *current_validation_id == validation_id
        ) {
            resumed = true;
            break;
        }
    }

    assert!(
        resumed,
        "order-only drift should be repaired before validation resumes"
    );
    assert!(
        unlocked,
        "validation should unlock the BMC before repairing boot-order drift"
    );

    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions.iter().any(|a| matches!(
            a,
            RedfishSimAction::IsBootOrderSetup { boot_interface_mac }
                if *boot_interface_mac == expected_boot_nic_mac
        )),
        "validation should check the boot order for the boot NIC, got: {actions:?}"
    );
    assert!(
        actions.iter().any(|a| matches!(
            a,
            RedfishSimAction::SetBootOrderDpuFirst { boot_interface_mac }
                if *boot_interface_mac == expected_boot_nic_mac
        )),
        "the drifted boot order should be restored for the boot NIC, got: {actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::MachineSetup { .. })),
        "order-only repair should preserve the configured HTTP boot device, got: {actions:?}"
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|l| *l == libredfish::EnabledDisabled::Enabled),
        "the BMC should be re-locked once the boot order is repaired"
    );
}

/// A malformed persisted run must fail before the controller requests a restart.
#[crate::sqlx_test]
async fn test_validation_reboot_rejects_unknown_run_state_before_power(pool: sqlx::PgPool) {
    let env = create_zero_dpu_test_env(pool).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let validation_id = MachineValidationId::new();
    // Typed writers cannot produce this unknown persisted state.
    sqlx::query(
        "INSERT INTO machine_validation (id, machine_id, name, state)
         VALUES ($1, $2, 'unknown-state', 'Unknown')",
    )
    .bind(validation_id)
    .bind(mh.host().id)
    .execute(&env.pool)
    .await
    .expect("insert validation with an unknown state");
    let state = ManagedHostState::Validation {
        validation_state: ValidationState::MachineValidation {
            machine_validation: MachineValidatingState::RebootHost { validation_id },
        },
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &state, 0).await;
    let previous_reboot = load_test_host(&env, &mh).await.status.last_reboot_requested;
    let checkpoint = env.redfish_sim.timepoint();

    env.run_machine_state_controller_iteration().await;

    let host = load_test_host(&env, &mh).await;
    assert_eq!(host.current_state(), &state);
    assert!(
        matches!(host.controller_state_outcome.as_ref(),
            Some(PersistentStateHandlerOutcome::Error { err, .. })
                if err.contains("invalid machine_validation.state: Unknown")
        ),
        "expected the persisted decoding error, got: {:?}",
        host.controller_state_outcome
    );
    assert_eq!(host.status.last_reboot_requested, previous_reboot);
    let actions = env.redfish_sim.actions_since(&checkpoint).all_hosts();
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::Power(_) | RedfishSimAction::PowerFailed(_)
        )),
        "an unreadable validation run must not request power control: {actions:?}"
    );
}

/// Exhausting the shared BIOS recovery budget during validation is terminal
/// for both the host repair and the active validation run.
#[crate::sqlx_test]
async fn test_validation_bios_setup_exhaustion_completes_active_validation(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let mh = create_managed_host(&env).await;
    let host_id = mh.host().id;
    let validation_id = on_demand_machine_validation(
        &env,
        host_id.into(),
        Vec::new(),
        Vec::new(),
        false,
        Vec::new(),
    )
    .await
    .validation_id
    .expect("on-demand validation should return an id");

    env.redfish_sim.set_is_bios_setup(false);
    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::PollingBootBiosSetup {
                    validation_id,
                    retry_count: 3,
                },
            },
        },
        16,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::Failed {
                details: FailureDetails {
                    cause: FailureCause::BiosSetupFailed { .. },
                    source: FailureSource::StateMachineArea(StateMachineArea::MainFlow),
                    ..
                },
                ..
            }
        ),
        "expected validation boot repair exhaustion to fail the host, got: {:?}",
        host.current_state()
    );
    assert_eq!(
        host.on_demand_machine_validation_request,
        Some(false),
        "terminal boot repair should clear the validation request"
    );

    let validation = db::machine_validation::find_by_id(&env.pool, &validation_id)
        .await
        .expect("validation run should still be queryable");
    assert!(
        matches!(
            validation.status.as_ref().map(|status| &status.state),
            Some(&MachineValidationState::Failed)
        ),
        "validation run should be marked failed, got: {:?}",
        validation.status
    );
    assert!(
        validation.end_time.is_some(),
        "terminal validation run should record an end time"
    );
}

/// When HostInit/PollingBiosSetup retry budget is exhausted, enter Failed and recover via is_bios_setup.
#[crate::sqlx_test]
async fn test_polling_bios_setup_exhausted_enters_failed_and_recovers_when_bios_setup_true(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    common::api_fixtures::site_explorer::seed_bmc_root_credentials(&env, &host_config)
        .await
        .unwrap();
    let mh = create_dpu_machine_in_waiting_for_network_install(&env, &host_config).await;
    let host_id = mh.host().id;
    assert!(host_id.machine_type().is_predicted_host());

    env.redfish_sim.set_is_bios_setup(false);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::PollingBiosSetup { retry_count: 3 },
        },
        16,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::Failed {
                    details: FailureDetails {
                        cause: FailureCause::BiosSetupFailed { .. },
                        source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
                        ..
                    },
                    ..
                }
            ),
            "expected ManagedHostState::Failed with BiosSetupFailed/HostInit, got: {:?}",
            host.current_state()
        );
    }

    env.redfish_sim.set_is_bios_setup(true);
    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::SetBootOrder { .. },
                }
            ),
            "expected recovery to reach HostInit/SetBootOrder, got: {:?}",
            host.current_state()
        );
    }
}

/// Assigned/HostPlatformConfiguration/PollingBiosSetup retry exhaustion enters InstanceState::Failed.
#[crate::sqlx_test]
async fn test_hpc_polling_bios_setup_exhausted_enters_failed_and_recovers_when_bios_setup_true(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    create_instance(&env, &mh, false, segment_id).await;
    let host_id = mh.host().id;

    env.redfish_sim.set_is_bios_setup(false);

    set_host_controller_state_stuck_in(
        &env,
        host_id,
        &ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::PollingBiosSetup {
                    retry_count: 3,
                },
            },
        },
        16,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::Assigned {
                    instance_state: InstanceState::Failed {
                        details: FailureDetails {
                            cause: FailureCause::BiosSetupFailed { .. },
                            source: FailureSource::StateMachineArea(
                                StateMachineArea::AssignedInstance
                            ),
                            ..
                        },
                        ..
                    },
                }
            ),
            "expected Assigned/InstanceState::Failed with BiosSetupFailed/AssignedInstance, got: {:?}",
            host.current_state()
        );
    }

    env.redfish_sim.set_is_bios_setup(true);
    env.run_machine_state_controller_iteration().await;

    {
        let host = mh.host().db_machine(&env.pool).await;
        assert!(
            matches!(
                host.current_state(),
                ManagedHostState::Assigned {
                    instance_state: InstanceState::HostPlatformConfiguration {
                        platform_config_state: HostPlatformConfigurationState::SetBootOrder { .. },
                    },
                }
            ),
            "expected recovery to reach HostPlatformConfiguration/SetBootOrder, got: {:?}",
            host.current_state()
        );
    }
}

#[crate::sqlx_test]
async fn test_host_reprovision_without_firmware_config_restores_lockdown(pool: sqlx::PgPool) {
    let mut config = crate::tests::common::api_fixtures::get_config();
    config.host_models = HashMap::new();
    let overrides = TestEnvOverrides::with_config(config);
    let env = create_zero_dpu_test_env_with_overrides(pool, overrides).await;
    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let state = ManagedHostState::HostReprovision {
        reprovision_state: model::machine::HostReprovisionState::CheckingFirmwareV2 {
            firmware_type: None,
            firmware_number: None,
        },
        retry_count: 1,
    };
    set_host_controller_state_stuck_in(&env, mh.host().id, &state, 0).await;
    env.redfish_sim
        .set_lockdown(libredfish::EnabledDisabled::Disabled);

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForLockdown { lockdown_info },
            } if lockdown_info.mode == LockdownMode::Enable
        ),
        "leaving a host reprovision without firmware config should restore lockdown, got {:?}",
        host.current_state()
    );
    assert!(
        env.redfish_sim
            .lockdown_states()
            .iter()
            .all(|state| *state == libredfish::EnabledDisabled::Enabled),
        "{:?}",
        env.redfish_sim.lockdown_states()
    );
}

async fn set_host_controller_state_stuck_in(
    env: &TestEnv,
    host_id: impl MachineIdSubtypeTrait,
    state: &ManagedHostState,
    minutes_in_state: i64,
) {
    let state_json = serde_json::to_value(state).unwrap();
    let ts = chrono::Utc::now() - chrono::Duration::minutes(minutes_in_state);
    let version = format!("V1-T{}", ts.timestamp_micros());

    let mut txn = env.db_txn().await;
    sqlx::query(
        "UPDATE machines SET \
            controller_state = $1, \
            controller_state_version = $2, \
            controller_state_outcome = NULL \
         WHERE id = $3",
    )
    .bind(sqlx::types::Json(&state_json))
    .bind(&version)
    .bind(host_id.to_machine_id())
    .execute(&mut *txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();
}

#[crate::sqlx_test]
async fn test_scout_heartbeat_timeout_alert_cleared_on_ready_transition(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let host_machine_id = mh.host().id;

    let mut txn = env.db_txn().await;
    sqlx::query(
        "UPDATE machines SET last_scout_contact_time = NOW() - INTERVAL '2 years' WHERE id = $1",
    )
    .bind(host_machine_id)
    .execute(&mut *txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    on_demand_machine_validation(&env, host_machine_id.into(), vec![], vec![], false, vec![]).await;

    let mut reached_validation = false;
    for _ in 0..5 {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation { .. }
            }
        ) {
            reached_validation = true;
            break;
        }
    }
    assert!(
        reached_validation,
        "host never transitioned from Ready to Validation"
    );

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        !host.health_reports.merges.contains_key("scout"),
        "expected scout_heartbeat_timeout alert to be cleared when leaving Ready"
    );
}

#[crate::sqlx_test]
async fn test_scout_heartbeat_timeout_alert_cleared_on_instance_creation_transition(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let host_machine_id = mh.host().id;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let mut txn = env.db_txn().await;
    sqlx::query(
        "UPDATE machines SET last_scout_contact_time = NOW() - INTERVAL '2 years' WHERE id = $1",
    )
    .bind(host_machine_id)
    .execute(&mut *txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    env.api
        .allocate_instance(Request::new(rpc::forge::InstanceAllocationRequest {
            instance_id: None,
            machine_id: Some(host_machine_id),
            instance_type_id: None,
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(single_interface_network_config(segment_id)),
                infiniband: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            metadata: Some(rpc::Metadata {
                name: "test_instance".to_string(),
                description: "tests/machine_states".to_string(),
                labels: vec![],
            }),
            allow_unhealthy_machine: true,
            external_validation_request_id: None,
        }))
        .await
        .unwrap();

    let mut reached_assigned = false;
    for _ in 0..5 {
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        if matches!(
            host.current_state(),
            ManagedHostState::Assigned {
                instance_state: InstanceState::DpaProvisioning
            } | ManagedHostState::Assigned {
                instance_state: InstanceState::WaitingForDpaToBeReady
            }
        ) {
            reached_assigned = true;
            break;
        }
    }

    assert!(
        reached_assigned,
        "host never transitioned from Ready to Assigned after instance allocation"
    );

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        !host.health_reports.merges.contains_key("scout"),
        "expected scout_heartbeat_timeout alert to be cleared when leaving Ready via instance creation"
    );
}

#[crate::sqlx_test]
async fn test_scout_heartbeat_timeout_alert_not_cleared_when_unhealthy_allocation_blocked(
    pool: sqlx::PgPool,
) {
    let mut config = get_config();
    config
        .host_health
        .prevent_allocations_on_scout_heartbeat_timeout = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mh = create_managed_host(&env).await;
    let host_machine_id = mh.host().id;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let mut txn = env.db_txn().await;
    sqlx::query(
        "UPDATE machines SET last_scout_contact_time = NOW() - INTERVAL '2 years' WHERE id = $1",
    )
    .bind(host_machine_id)
    .execute(&mut *txn)
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let err = env
        .api
        .allocate_instance(Request::new(rpc::forge::InstanceAllocationRequest {
            instance_id: None,
            machine_id: Some(host_machine_id),
            instance_type_id: None,
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(single_interface_network_config(segment_id)),
                infiniband: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            metadata: Some(rpc::Metadata {
                name: "test_instance".to_string(),
                description: "tests/machine_states".to_string(),
                labels: vec![],
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(matches!(host.current_state(), ManagedHostState::Ready));
    assert!(
        host.health_reports.merges.contains_key("scout"),
        "expected scout_heartbeat_timeout alert to remain when unhealthy allocation is blocked"
    );
}

#[crate::sqlx_test]
async fn test_tpm_logging(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let dpu_machine_id = create_dpu_machine(&env, &host_config).await;

    let machine_interface_id = host_discover_dhcp(&env, &host_config, &dpu_machine_id).await;

    host_discover_machine(&env, &host_config, machine_interface_id).await;

    let mut discovery_info =
        DiscoveryInfo::try_from(model::hardware_info::HardwareInfo::from(&host_config)).unwrap();
    discovery_info.tpm_ek_certificate = Some(BASE64_STANDARD.encode(TEST_TPM.ek_cert()));
    discovery_info.attest_key_info = Some(TEST_TPM.key_info());
    let result = env
        .api
        .discover_machine(Request::new(MachineDiscoveryInfo {
            machine_interface_id: Some(machine_interface_id),
            discovery_data: Some(DiscoveryData::Info(discovery_info)),
            create_machine: false,
            ..Default::default()
        }))
        .await;

    let err = result.expect_err("Expected FK violation from mismatched TPM");
    assert_eq!(err.code(), Code::PermissionDenied);
}

#[crate::sqlx_test]
async fn test_host_discovery_without_tpm_cert_does_not_downgrade_existing_tpm_identity(
    pool: sqlx::PgPool,
) {
    let mut config = get_config();
    config.tpm_required = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host_config = env.managed_host_config();
    let dpu_machine_id = create_dpu_machine(&env, &host_config).await;

    let machine_interface_id = host_discover_dhcp(&env, &host_config, &dpu_machine_id).await;

    host_discover_machine(&env, &host_config, machine_interface_id).await;

    let mut discovery_info =
        DiscoveryInfo::try_from(model::hardware_info::HardwareInfo::from(&host_config)).unwrap();
    discovery_info.tpm_ek_certificate = None;

    let result = env
        .api
        .discover_machine(Request::new(MachineDiscoveryInfo {
            machine_interface_id: Some(machine_interface_id),
            discovery_data: Some(DiscoveryData::Info(discovery_info)),
            create_machine: false,
            ..Default::default()
        }))
        .await;

    let err = result.expect_err("Expected serial fallback to be rejected");
    assert_eq!(err.code(), Code::PermissionDenied);
}

/// Spins up a test env configured for zero-DPU hosts plus a zero-DPU
/// managed host, and inserts a bare `instances` row attached to it,
/// which is the minimal state needed to exercise the state controller
/// for an assigned host (which would otherwise bail early if
/// `mh_snapshot.instance` is `None`).
async fn zero_dpu_host_with_instance(pool: sqlx::PgPool) -> (TestEnv, TestManagedHost) {
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            site_prefixes: Some(vec![
                IpNetwork::new(
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
                IpNetwork::new(
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
            ]),
            ..Default::default()
        },
    )
    .await;
    create_host_inband_network_segment(&env.api, None).await;

    let mh = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    assert!(
        mh.dpu_ids.is_empty(),
        "zero-DPU fixture should produce no DPU machines"
    );

    // Provide valid empty configs explicitly so the state controller can
    // load the snapshot.
    //
    // TODO(chet): It looks like a handful of `instances` column "defaults"
    // are stale JSON shapes that don't match the current Rust structs (e.g.
    // `network_config` defaults to '{}' but `InstanceNetworkConfig` requires
    // an `interfaces` field; and `nvlink_config` defaults to '{"nvlink_gpus": []}'
    // but the struct expects `gpu_configs`). I want to say lol here, so lol.
    let mut txn = env.pool.txn_begin().await.unwrap();
    sqlx::query(
        "INSERT INTO instances (machine_id, network_config, nvlink_config) \
         VALUES ($1, '{\"interfaces\": []}'::jsonb, '{\"gpu_configs\": []}'::jsonb)",
    )
    .bind(mh.host().id)
    .execute(txn.as_mut())
    .await
    .unwrap();
    txn.commit().await.unwrap();

    (env, mh)
}

/// Set the host directly into an `Assigned { instance_state }` state
/// and commit so the next state controller iteration picks it up.
async fn set_assigned_state(env: &TestEnv, host_id: &HostMachineId, instance_state: InstanceState) {
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        txn.as_mut(),
        host_id,
        &ManagedHostState::Assigned { instance_state },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
}

async fn load_host_state(env: &TestEnv, host_id: &HostMachineId) -> ManagedHostState {
    db::machine::find_one(
        &env.pool,
        host_id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .expect("host should exist")
    .current_state()
    .clone()
}

#[crate::sqlx_test]
async fn test_waiting_for_reboot_checks_health_for_zero_dpu(pool: sqlx::PgPool) {
    let (env, mh) = zero_dpu_host_with_instance(pool).await;
    let host_id = mh.id;
    set_assigned_state(&env, &host_id, InstanceState::WaitingForRebootToReady).await;

    let health_source = "test-reboot-health-gate";
    let mut blocking_health = HealthReport::empty(health_source.to_string());
    blocking_health.alerts.push(HealthProbeAlert {
        id: HealthProbeId::sku_validation(),
        target: None,
        in_alert_since: None,
        message: "test host health alert".to_string(),
        tenant_message: None,
        classifications: vec![HealthAlertClassification::prevent_host_state_changes()],
    });
    simulate_hardware_health_report(&env, &host_id, blocking_health).await;

    // The aggregate health gate applies even when the host has no managed DPU.
    env.run_machine_state_controller_iteration().await;
    assert_eq!(
        load_host_state(&env, &host_id).await,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForRebootToReady,
        }
    );

    let host_machine = mh.host().db_machine(&env.pool).await;
    let Some(PersistentStateHandlerOutcome::Wait { reason, .. }) =
        &host_machine.controller_state_outcome
    else {
        panic!("host health alert should persist a Wait outcome");
    };
    assert_eq!(
        reason,
        "Waiting for lifecycle-blocking host health alerts to clear before PXE reboot"
    );

    // Clearing the alert preserves the normal zero DPU reboot path.
    simulate_hardware_health_report(
        &env,
        &host_id,
        HealthReport::empty(health_source.to_string()),
    )
    .await;
    env.run_machine_state_controller_iteration().await;
    assert_eq!(
        load_host_state(&env, &host_id).await,
        ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        }
    );
}

#[crate::sqlx_test]
async fn test_waiting_for_extension_services_config_skips_for_zero_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, mh) = zero_dpu_host_with_instance(pool).await;
    set_assigned_state(
        &env,
        &mh.id,
        InstanceState::WaitingForExtensionServicesConfig,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    assert!(matches!(
        load_host_state(&env, &mh.id).await,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForRebootToReady,
        }
    ));
    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_dpus_to_up_skips_wait_for_zero_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, mh) = zero_dpu_host_with_instance(pool).await;
    set_assigned_state(&env, &mh.id, InstanceState::WaitingForDpusToUp).await;

    env.run_machine_state_controller_iteration().await;

    // Without the zero-DPU guard the handler would have returned a
    // "Waiting for DPUs to come up" wait and the state would be
    // unchanged. With the guard, we proceed past the wait into the
    // termination/reboot path.
    let state = load_host_state(&env, &mh.id).await;
    assert!(
        !matches!(
            state,
            ManagedHostState::Assigned {
                instance_state: InstanceState::WaitingForDpusToUp,
            }
        ),
        "expected to advance past WaitingForDpusToUp, got: {state:?}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_dpu_reprovision_errors_for_zero_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, mh) = zero_dpu_host_with_instance(pool).await;
    set_assigned_state(
        &env,
        &mh.id,
        InstanceState::DPUReprovision {
            dpu_states: DpuReprovisionStates {
                states: HashMap::new(),
            },
        },
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    // The guard returns an error, which the state controller surfaces
    // as a handler failure rather than silently advancing. The host
    // should not have transitioned out of DPUReprovision.
    assert!(matches!(
        load_host_state(&env, &mh.id).await,
        ManagedHostState::Assigned {
            instance_state: InstanceState::DPUReprovision { .. },
        }
    ));
    Ok(())
}

/// Host-level `ManagedHostState::DPUReprovision` (different from the
/// instance-scoped `InstanceState::DPUReprovision` covered above) is only
/// entered from `Ready` when `dpu_reprovisioning_needed()` returns true;
/// this requires non-empty DPUs. Reaching it with a zero-DPU host is a
/// bug: without the explicit guard the empty loop would fall through
/// to `do_nothing()` and the host would sit in the state forever.
/// Verify the guard surfaces a loud error instead.
#[crate::sqlx_test]
async fn test_host_level_dpu_reprovision_errors_for_zero_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, mh) = zero_dpu_host_with_instance(pool).await;

    let mut txn = env.db_txn().await;
    db::machine::update_state(
        txn.as_mut(),
        &mh.id,
        &ManagedHostState::DPUReprovision {
            dpu_states: DpuReprovisionStates {
                states: HashMap::new(),
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    // The guard returns an error, which the state controller surfaces as
    // a handler failure rather than silently advancing. The host stays in
    // DPUReprovision.
    assert!(matches!(
        load_host_state(&env, &mh.id).await,
        ManagedHostState::DPUReprovision { .. }
    ));
    Ok(())
}

/// Deprovision cleanup restarts the host into the scout image that machine
/// validation uses, so validation waits for that boot instead of restarting the
/// host again; once the host has booted since that restart, validation
/// restarts it as before.
#[crate::sqlx_test]
async fn test_cleanup_validation_waits_for_pending_cleanup_restart(pool: sqlx::PgPool) {
    struct Case {
        scenario: &'static str,
        boot_reported_after_cleanup_restart: bool,
        expected_restarts: usize,
    }
    let env = create_test_env(pool).await;
    for case in [
        Case {
            scenario: "cleanup restart not yet booted",
            boot_reported_after_cleanup_restart: false,
            expected_restarts: 1,
        },
        Case {
            scenario: "host booted since the cleanup restart",
            boot_reported_after_cleanup_restart: true,
            expected_restarts: 2,
        },
    ] {
        let mh = create_managed_host(&env).await;
        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        db::machine::advance(
            &host,
            &mut txn,
            &ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::HostCleanup {
                    boss_controller_id: None,
                },
                cleanup_context: CleanupContext::Deprovision,
            },
            None,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let mut txn = env.db_txn().await;
        let host = mh.host().db_machine(&mut txn).await;
        db::machine::update_reboot_time(&host, &mut txn)
            .await
            .unwrap();
        db::machine::update_cleanup_time(&host, &mut txn)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        let redfish_timepoint = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &mh.id,
            1,
            false,
            |machine| {
                matches!(
                    machine.current_state(),
                    ManagedHostState::BomValidating { .. }
                )
            },
        )
        .await;
        if case.boot_reported_after_cleanup_restart {
            mh.host().reboot_completed().await;
        }
        env.run_machine_state_controller_iteration_until_state_condition(&mh.id, 3, |machine| {
            matches!(
                machine.current_state(),
                ManagedHostState::Validation {
                    validation_state: ValidationState::MachineValidation {
                        machine_validation: MachineValidatingState::MachineValidating { .. },
                    },
                }
            )
        })
        .await;

        let restarts = env
            .redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts()
            .into_iter()
            .filter(|action| {
                matches!(
                    action,
                    RedfishSimAction::Power(libredfish::SystemPowerControl::ForceRestart)
                )
            })
            .count();
        assert_eq!(restarts, case.expected_restarts, "{}", case.scenario);
    }
}
