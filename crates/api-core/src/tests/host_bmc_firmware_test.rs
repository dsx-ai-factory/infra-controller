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
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use carbide_firmware::test_support::script_setup;
use carbide_machine_controller::config::{FirmwareGlobal, TimePeriod};
use carbide_machine_controller::handler::{
    MAX_NEW_FIRMWARE_REPORTED_RESET_RETRIES, MachineStateHandlerBuilder,
};
use carbide_uuid::machine::StableHostMachineId;
use common::api_fixtures::instance::TestInstance;
use common::api_fixtures::{
    self, TestEnv, TestManagedHost, create_test_env_with_overrides, get_config,
};
use db::TransactionVending as _;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::firmware::{
    Firmware, FirmwareComponent, FirmwareComponentType, FirmwareEntry, FirmwareFileArtifact,
};
use model::instance::status::tenant::TenantState;
use model::machine::{HostReprovisionState, InstanceState, ManagedHostState};
use model::machine_update_module::HOST_FW_UPDATE_HEALTH_REPORT_SOURCE;
use model::test_support::HardwareInfoTemplate;
use regex::Regex;
use rpc::forge::forge_server::Forge;
use rpc::model::instance::snapshot::instance_snapshot_derive_status;
use temp_dir::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;
use tonic::Request;

use crate::CarbideResult;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common;
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_managed_host_with_hardware_info_template, create_test_env,
};

// Inspect the persisted state before each pass so a failed attempt cannot be
// hidden by a later retry. The watchdog bounds completion; requeue stays off
// so every controller transition is checked.
async fn run_until_reprovision_state(
    env: &TestEnv,
    mh: &TestManagedHost,
    expected_state: &str,
    mut state_check: impl FnMut(&HostReprovisionState) -> bool,
) {
    let mut last_state = None;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let host = db::machine::find_one(&env.pool, &mh.id, Default::default())
                .await
                .unwrap()
                .unwrap();
            last_state = Some(host.state.value);
            let reprovision_state = match last_state.as_ref().unwrap() {
                ManagedHostState::HostReprovision {
                    reprovision_state, ..
                }
                | ManagedHostState::Assigned {
                    instance_state: InstanceState::HostReprovision { reprovision_state },
                } => reprovision_state,
                state => panic!(
                    "machine {} left reprovisioning while waiting for {expected_state}: {state:?}",
                    mh.id
                ),
            };
            if state_check(reprovision_state) {
                return;
            }
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "machine {} did not reach {expected_state} within 30 seconds; last observed state: {last_state:?}",
            mh.id
        )
    });
}

async fn run_until_firmware_upgrade_started(
    env: &TestEnv,
    mh: &TestManagedHost,
    expected_firmware_type: FirmwareComponentType,
    expected_firmware_number: u32,
) {
    let mut first_poll = true;
    run_until_reprovision_state(env, mh, "WaitingForFirmwareUpgrade", |state| {
        if first_poll {
            assert!(
                matches!(state, HostReprovisionState::WaitingForUpload { .. }),
                "machine {} should enter WaitingForUpload before polling: {state:?}",
                mh.id
            );
            first_poll = false;
        }
        match state {
            HostReprovisionState::WaitingForUpload {
                firmware_type,
                firmware_number,
                ..
            }
            | HostReprovisionState::WaitingForFirmwareUpgrade {
                firmware_type,
                firmware_number,
                ..
            } => {
                assert_eq!(
                    *firmware_type, expected_firmware_type,
                    "unexpected firmware component for machine {}: {state:?}",
                    mh.id
                );
                assert_eq!(
                    *firmware_number,
                    Some(expected_firmware_number),
                    "unexpected firmware index for machine {}: {state:?}",
                    mh.id
                );
                matches!(
                    state,
                    HostReprovisionState::WaitingForFirmwareUpgrade { .. }
                )
            }
            _ => panic!(
                "machine {} left the upload phase before WaitingForFirmwareUpgrade: {state:?}",
                mh.id
            ),
        }
    })
    .await;
}

#[crate::sqlx_test]
async fn test_postingestion_bmc_upgrade(pool: sqlx::PgPool) -> CarbideResult<()> {
    // Keep the large nested futures on the heap so the test stays within libtest's thread stack.
    // Create an environment with one managed host in the ready state.
    let mut config = get_config();
    let component = config
        .host_models
        .get_mut("1")
        .unwrap()
        .components
        .get_mut(&FirmwareComponentType::Bmc)
        .unwrap();
    let firmware = component
        .known_firmware
        .iter_mut()
        .find(|entry| entry.default)
        .unwrap();
    // This chain uploads local filenames. Its configured URL must still stay out of queue and chain logs.
    firmware.url = Some("https://firmware.invalid/?sig=private-chain".into());
    let env = Box::pin(create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config),
    ))
    .await;

    let mh = Box::pin(common::api_fixtures::create_managed_host(&env)).await;
    env.redfish_sim.set_firmware_upload_delay(Duration::ZERO);

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );

    Box::pin(test_postingestion_bmc_upgrade_uefi(
        &env,
        &mh,
        &update_manager,
    ))
    .await?;
    Box::pin(test_postingestion_bmc_upgrade_bmc(&env, &mh)).await?;
    Box::pin(test_postingestion_bmc_upgrade_complete(
        &env,
        &mh,
        &update_manager,
    ))
    .await
}

async fn test_postingestion_bmc_upgrade_uefi(
    env: &TestEnv,
    mh: &TestManagedHost,
    update_manager: &MachineUpdateManager,
) -> CarbideResult<()> {
    // Update manager should notice that the host is underversioned, setting the request to update it
    update_manager.run_single_iteration().await.unwrap();

    // Check that we're properly marking it as upgrade needed
    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Uefi, 0).await;

    // It should have "started" a UEFI upgrade
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForFirmwareUpgrade { firmware_type, .. } = reprovision_state
    else {
        panic!("Not in WaitingForFirmwareUpgrade");
    };
    assert_eq!(firmware_type, &FirmwareComponentType::Uefi);

    // The faked Redfish task will immediately show as completed, but we won't proceed further because "site explorer" (ie us) has not re-reported the info.
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::ResetForNewFirmware { .. } = reprovision_state else {
        panic!("Not in reset {reprovision_state:?}");
    };

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::NewFirmwareReportedWait { .. } = reprovision_state else {
        panic!("Not in waiting {reprovision_state:?}");
    };

    // "Site explorer" pass
    let endpoints = db::explored_endpoints::find_by_ips(
        txn.as_mut(),
        vec![host.status.bmc_info.ip_addr().unwrap()],
    )
    .await
    .unwrap();
    let mut endpoint = endpoints.into_iter().next().unwrap();
    endpoint.report.service[0].inventories[1].version = Some("1.13.2".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Uefi, "1.13.2".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            host.status.bmc_info.ip_addr().unwrap(),
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::CheckingFirmwareRepeatV2 { .. } = reprovision_state else {
        panic!("Not in reset {reprovision_state:?}");
    };

    Ok(())
}

async fn test_postingestion_bmc_upgrade_bmc(
    env: &TestEnv,
    mh: &TestManagedHost,
) -> CarbideResult<()> {
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Bmc, 0).await;

    // It should have "started" a BMC upgrade now
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForFirmwareUpgrade {
        firmware_type,
        firmware_number,
        ..
    } = reprovision_state
    else {
        panic!("Not in WaitingForFirmwareUpgrade");
    };
    assert_eq!(firmware_type, &FirmwareComponentType::Bmc);
    assert_eq!(firmware_number, &Some(0));

    // The next artifact is selected but a full queue must defer its upload.
    let (guard, read_logs) = carbide_instrument::testing::capture_logs_on_current_thread();
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    let busy = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
        .hardware_models(env.config.get_firmware_config())
        .upload_limiter(Arc::new(tokio::sync::Semaphore::new(0)))
        .build();
    let previous = std::mem::replace(&mut *env.machine_state_handler.inner.lock().await, busy);
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    env.override_machine_state_controller_handler(previous)
        .await;
    drop(guard);
    let logs = read_logs();
    for log in &logs {
        assert!(!format!("{log:?}").contains("private-"), "{log:?}");
    }
    for message in [
        "Moving firmware chain step to CheckingFirmware",
        "Deferring installation, too many uploads already active",
    ] {
        let event = logs
            .iter()
            .find(|log| log.message == message)
            .unwrap_or_else(|| panic!("missing {message}"));
        assert_eq!(event.field("machine_id"), Some(mh.id.to_string().as_str()));
        assert_eq!(event.field("firmware_type"), Some("BMC"));
        assert_eq!(event.field("final_version"), Some("6.00.30.00"));
        assert_eq!(event.field("firmware_number"), Some("1"));
        assert_eq!(
            event.field("bmc_ip_address"),
            Some(host.status.bmc_info.ip_addr().unwrap().to_string().as_str())
        );
    }
    let deferred = mh.host().db_machine(&env.pool).await;
    assert!(matches!(
        deferred.current_state(),
        ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::CheckingFirmwareV2 {
                firmware_type: Some(FirmwareComponentType::Bmc),
                firmware_number: Some(1)
            },
            ..
        }
    ));

    // CheckingFirmware -> WaitingForUpload (firmware_number: 1)
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Bmc, 1).await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForFirmwareUpgrade {
        firmware_type,
        firmware_number,
        ..
    } = reprovision_state
    else {
        panic!("Not in WaitingForFirmwareUpgrade {reprovision_state:?}");
    };
    assert_eq!(firmware_type, &FirmwareComponentType::Bmc);
    assert_eq!(*firmware_number, Some(1));

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::ResetForNewFirmware { .. } = reprovision_state else {
        panic!("Not in reset {reprovision_state:?}");
    };

    // "Site explorer" pass to indicate that we're at the desired version
    let endpoints = db::explored_endpoints::find_by_ips(
        txn.as_mut(),
        vec![host.status.bmc_info.ip_addr().unwrap()],
    )
    .await?;
    let mut endpoint = endpoints.into_iter().next().unwrap();
    endpoint.report.service[0].inventories[0].version = Some("6.00.30.00".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Bmc, "6.00.30.00".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            host.status.bmc_info.ip_addr().unwrap(),
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    db::machine_topology::update_firmware_version_by_machine_id(
        &mut txn,
        &host.id,
        "6.00.30.00",
        "1.2.3",
    )
    .await?;
    txn.commit().await.unwrap();
    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::NewFirmwareReportedWait { .. } = reprovision_state else {
        panic!("Not in waiting {reprovision_state:?}");
    };

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    Ok(())
}

async fn test_postingestion_bmc_upgrade_complete(
    env: &TestEnv,
    mh: &TestManagedHost,
    update_manager: &MachineUpdateManager,
) -> CarbideResult<()> {
    // It should be checking
    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::CheckingFirmwareRepeatV2 { .. } = reprovision_state else {
        panic!("Not in checking");
    };

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    // Now we should be back waiting for lockdown to resolve
    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostInit { .. } = host.current_state() else {
        panic!("Not in HostInit");
    };

    // Step until we reach ready
    env.run_machine_state_controller_iteration().await;

    // Now let update manager run again, it should not put us back to reprovisioning.
    update_manager.run_single_iteration().await?;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_none()); // Should be cleared or we'd right back in
    assert!(host.status.update_complete);
    let reqs = db::host_machine_update::find_upgrade_needed(&env.pool, true, false).await?;
    assert!(reqs.is_empty());

    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_pending_host_firmware_update_count")
            .unwrap(),
        "0"
    );
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_active_host_firmware_update_count")
            .unwrap(),
        "0"
    );

    // Validate update_firmware_version_by_machine_id behavior
    assert_eq!(
        host.status.bmc_info.firmware_version,
        Some("6.00.30.00".to_string())
    );
    assert_eq!(
        host.status
            .hardware_info
            .as_ref()
            .unwrap()
            .dmi_data
            .clone()
            .unwrap()
            .bios_version,
        "1.2.3".to_string()
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_host_fw_upgrade_enabledisable_global_enabled(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let (env, mh) = test_host_fw_upgrade_enabledisable_generic(pool, true).await?;
    let host_machine_id = mh.host().id;

    // Check that if it's globally enabled but specifically disabled, we don't request updates.
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::set_firmware_autoupdate(&mut txn, &host_machine_id, Some(false)).await?;
    txn.commit().await.unwrap();

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    update_manager.run_single_iteration().await?;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    assert!(host.host_reprovision_requested.is_none());

    // Now switch it to unspecified and it should get a request
    db::machine::set_firmware_autoupdate(&mut txn, &host_machine_id, None).await?;
    txn.commit().await.unwrap();

    update_manager.run_single_iteration().await?;
    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    Ok(())
}

#[crate::sqlx_test]
async fn test_host_fw_upgrade_enabledisable_global_disabled(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let (env, mh) = test_host_fw_upgrade_enabledisable_generic(pool, false).await?;
    let host_machine_id = mh.host().id;
    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    update_manager.run_single_iteration().await?;

    // Globally disabled, so it should not have requested an update
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    assert!(host.host_reprovision_requested.is_none());

    tracing::info!("setting update");
    // Now specifically enable it, and an update should be requested.
    db::machine::set_firmware_autoupdate(&mut txn, &host_machine_id, Some(true)).await?;
    txn.commit().await.unwrap();

    tracing::info!("run iteration");
    update_manager.run_single_iteration().await?;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    Ok(())
}

async fn test_host_fw_upgrade_enabledisable_generic(
    pool: sqlx::PgPool,
    global_enabled: bool,
) -> CarbideResult<(TestEnv, TestManagedHost)> {
    // Create an environment with one managed host in the ready state.  Tweak the default config to enable or disable firmware global autoupdate.
    let mut config = get_config();
    config.firmware_global.autoupdate = global_enabled;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;

    Ok((env, mh))
}

#[test]
fn test_merge_firmware_configs() -> Result<(), eyre::Report> {
    let tmpdir = TempDir::with_prefix("test_merge_firmware_configs")?;

    // B_1 comes later alphabetically but because it's written first, should be parsed first
    test_merge_firmware_configs_write(
        &tmpdir,
        "dir_B_1",
        r#"
vendor = "Dell"
model = "PowerEdge R750"
[components.uefi]
current_version_reported_as = "^Installed-.*__BIOS.Setup."
preingest_upgrade_when_below = "1.0"
known_firmware = [
    # Set version to match the version that the firmware will give, and for filename change filename.bin to the filename you specified in Dockerfile.  Leave everything else as it is.
    { version = "1.0", filename = "/opt/fw/dell-r750-bmc-1.0/filename.bin", default = true },
]
    "#,
    )?;
    // Even though the file modification time has a precision of nanoseconds, the two files can have matching times, so we have to wait a bit.
    std::thread::sleep(Duration::from_millis(100));
    test_merge_firmware_configs_write(
        &tmpdir,
        "dir_A_2",
        r#"
vendor = "Dell"
model = "PowerEdge R750"
[components.uefi]
current_version_reported_as = "^Installed-.*__BIOS.Setup."
preingest_upgrade_when_below = "1.1"
known_firmware = [
    # Set version to match the version that the firmware will give, and for filename change filename.bin to the filename you specified in Dockerfile.  Leave everything else as it is.
    { version = "2.0", filename = "/opt/fw/dell-r750-bmc-2.0/filename.bin", default = true },
]
    "#,
    )?;
    // And a directory that has no metadata, just to make sure we don't panic
    let mut dir = tmpdir.path().to_path_buf();
    dir.push("bad");
    fs::create_dir_all(dir)?;

    let mut cfg = api_fixtures::get_config();
    cfg.firmware_global.firmware_directory = tmpdir.path().to_path_buf();
    let cfg = cfg.get_firmware_config();

    let model = cfg
        .create_snapshot()
        .find(bmc_vendor::BMCVendor::Dell, "PowerEdge R750")
        .unwrap();

    drop(tmpdir);

    assert_eq!(
        model
            .components
            .get(&FirmwareComponentType::Bmc)
            .unwrap()
            .known_firmware
            .len(),
        3
    );
    let uefi = model.components.get(&FirmwareComponentType::Uefi).unwrap();
    assert_eq!(uefi.preingest_upgrade_when_below, Some("1.1".to_string()));

    assert_eq!(uefi.known_firmware.len(), 3);
    for x in &uefi.known_firmware {
        match x.version.as_str() {
            "1.0" => {
                assert!(!x.default);
            }
            "2.0" => {
                assert!(x.default);
            }
            "1.13.2" => {
                assert!(!x.default);
            }
            _ => {
                panic!("Wrong version {x:?}");
            }
        }
    }

    Ok(())
}

fn test_merge_firmware_configs_write(
    tmpdir: &TempDir,
    name: &str,
    contents: &str,
) -> Result<(), eyre::Report> {
    let mut dir = tmpdir.path().to_path_buf();
    dir.push(name);
    fs::create_dir_all(&dir)?;
    let mut file = dir;
    file.push("metadata.toml");
    fs::write(file, contents)?;

    Ok(())
}

#[crate::sqlx_test]
async fn test_instance_upgrading_false(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_instance_upgrading_actual(&pool, false).await.unwrap();
    Ok(())
}
#[crate::sqlx_test]
async fn test_instance_upgrading_true(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_instance_upgrading_actual(&pool, true).await.unwrap();
    Ok(())
}

async fn test_instance_upgrading_actual(
    pool: &sqlx::PgPool,
    with_ignore_request: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = common::api_fixtures::get_config();
    if with_ignore_request {
        config.machine_updater.instance_autoreboot_period = Some(TimePeriod {
            start: chrono::Utc::now()
                .checked_add_signed(chrono::TimeDelta::new(-300, 0).unwrap())
                .unwrap(),
            end: chrono::Utc::now()
                .checked_add_signed(chrono::TimeDelta::new(300, 0).unwrap())
                .unwrap(),
        });
    }
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let tinstance = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    env.redfish_sim.set_firmware_upload_delay(Duration::ZERO);

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );

    // Single iteration now starts it
    update_manager.run_single_iteration().await.unwrap();

    if with_ignore_request {
        // Shouldn't need a "manual" OK
    } else {
        // A tick of the state machine, but we don't start anything yet and it's still in assigned/ready
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
            panic!("Unexpected state {:?}", host.state);
        };
        let InstanceState::Ready = instance_state else {
            panic!("Unexpecte instance state {:?}", host.state);
        };

        // Simulate a tenant OKing the request
        let request = rpc::forge::InstancePowerRequest {
            instance_id: tinstance.id.into(),
            operation: rpc::forge::instance_power_request::Operation::PowerReset.into(),
            boot_with_custom_ipxe: false,
            apply_updates_on_reboot: true,
        };
        let request = Request::new(request);
        env.api.invoke_instance_power(request).await.unwrap();
    }

    // Box::pin to keep the nested future on the heap and limit the outer state machine size.
    Box::pin(test_instance_upgrading_actual_part_2(
        &env,
        &mh,
        &tinstance,
        &update_manager,
    ))
    .await
}

async fn test_instance_upgrading_actual_part_2(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    update_manager: &MachineUpdateManager,
) -> Result<(), Box<dyn std::error::Error>> {
    // Check that the TenantState is what we expect based on the instance/machine state.
    let host = mh.host().db_machine(&env.pool).await;
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Configuring
    );

    // A tick of the state machine, now we begin.
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::BootingWithDiscoveryImage { .. } = instance_state else {
        panic!("Unexpected instance state {:?}", host.state);
    };

    let instance = tinstance.db_instance(&env.pool).await;
    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    assert!(host.host_reprovision_requested.is_some());
    println!("{:?}", host.health_reports);
    assert!(
        host.health_reports
            .merges
            .contains_key(HOST_FW_UPDATE_HEALTH_REPORT_SOURCE)
    );

    // Simulate agent saying it's booted so we can continue
    mh.host().forge_agent_control().await;

    env.run_machine_state_controller_iteration().await;

    // Should check firmware next
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::CheckingFirmwareV2 { .. } = reprovision_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    assert!(host.host_reprovision_requested.is_some());

    let instance = tinstance.db_instance(&env.pool).await;
    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    let request = Request::new(mh.id);
    env.api.reset_host_reprovisioning(request).await?;

    // Next one should start a UEFI upgrade
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Uefi, 0).await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::WaitingForFirmwareUpgrade { firmware_type, .. } = reprovision_state
    else {
        panic!("Not in WaitingForFirmwareUpgrade: {:?}", host.state);
    };
    assert_eq!(firmware_type, FirmwareComponentType::Uefi);

    // Verify expected TenantState
    let instance = tinstance.db_instance(&env.pool).await;
    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // The faked Redfish task will immediately show as completed, but we won't proceed further because "site explorer" (ie us) has not re-reported the info.
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::ResetForNewFirmware { .. } = reprovision_state else {
        panic!("Not in reset {reprovision_state:?}");
    };

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;
    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::NewFirmwareReportedWait { .. } = reprovision_state else {
        panic!("Not in waiting {reprovision_state:?}");
    };

    // "Site explorer" pass
    let endpoints = db::explored_endpoints::find_by_ips(
        txn.as_mut(),
        vec![host.status.bmc_info.ip_addr().unwrap()],
    )
    .await
    .unwrap();
    let mut endpoint = endpoints.into_iter().next().unwrap();
    endpoint.report.service[0].inventories[1].version = Some("1.13.2".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Uefi, "1.13.2".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            host.status.bmc_info.ip_addr().unwrap(),
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );

    // Check that the TenantState is what we expect based on the instance/machine state.
    let host = mh.host().db_machine(&mut txn).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    txn.commit().await.unwrap();

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::CheckingFirmwareRepeatV2 { .. } = reprovision_state else {
        panic!("Not in reset {reprovision_state:?}");
    };

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;
    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // Box::pin to keep the nested future on the heap and limit the outer state machine size.
    Box::pin(test_instance_upgrading_actual_part_3(
        env,
        mh,
        tinstance,
        update_manager,
    ))
    .await
}

async fn test_instance_upgrading_actual_part_3(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    update_manager: &MachineUpdateManager,
) -> Result<(), Box<dyn std::error::Error>> {
    // Start the first of two chained BMC uploads.
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Bmc, 0).await;

    // It should have "started" a BMC upgrade now (first file out of 2)
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::WaitingForFirmwareUpgrade {
        firmware_type,
        firmware_number,
        ..
    } = reprovision_state
    else {
        panic!("Not in WaitingForFirmwareUpgrade");
    };
    assert_eq!(firmware_type, FirmwareComponentType::Bmc);
    assert_eq!(firmware_number, Some(0));
    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // Another state machine pass
    // WaitingForFirmwareUpgrade -> CheckingFirmware (firmware_number: 1)
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::CheckingFirmwareV2 {
        firmware_number, ..
    } = reprovision_state
    else {
        panic!("Not in CheckingFirmware: {reprovision_state:?}");
    };
    assert_eq!(firmware_number, Some(1));

    // CheckingFirmware -> WaitingForUpload (firmware_number: 1)
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    run_until_firmware_upgrade_started(env, mh, FirmwareComponentType::Bmc, 1).await;
    // WaitingForFirmwareUpgrade -> ResetForNewFirmware
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::ResetForNewFirmware {
        firmware_number, ..
    } = reprovision_state
    else {
        panic!("Not in reset {reprovision_state:?}");
    };

    assert_eq!(firmware_number, Some(1));

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&mut txn).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // "Site explorer" pass to indicate that we're at the desired version
    let endpoints = db::explored_endpoints::find_by_ips(
        txn.as_mut(),
        vec![host.status.bmc_info.ip_addr().unwrap()],
    )
    .await
    .unwrap();
    let mut endpoint = endpoints.into_iter().next().unwrap();
    endpoint.report.service[0].inventories[0].version = Some("6.00.30.00".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Bmc, "6.00.30.00".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            host.status.bmc_info.ip_addr().unwrap(),
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    db::machine_topology::update_firmware_version_by_machine_id(
        &mut txn,
        &host.id,
        "6.00.30.00",
        "1.2.3",
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::NewFirmwareReportedWait { .. } = reprovision_state else {
        panic!("Not in waiting {reprovision_state:?}");
    };

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // Another state machine pass
    env.run_machine_state_controller_iteration().await;

    // It should be checking
    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::HostReprovision { reprovision_state } = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };
    let HostReprovisionState::CheckingFirmwareRepeatV2 { .. } = reprovision_state else {
        panic!("Not in checking");
    };

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Updating
    );

    // Another state machine pass, and we should be complete
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::Assigned { instance_state } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };
    let InstanceState::Ready = instance_state else {
        panic!("Unexpected state {:?}", host.state)
    };

    // Check that the TenantState is what we expect based on the instance/machine state.
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Configuring
    );

    update_manager.run_single_iteration().await.unwrap();

    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_none());
    let reqs = db::host_machine_update::find_upgrade_needed(&env.pool, true, false)
        .await
        .unwrap();
    assert!(reqs.is_empty());

    // Make sure TenantState agrees
    let instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        TenantState::Configuring
    );

    // Validate update_firmware_version_by_machine_id behavior
    assert_eq!(
        host.status.bmc_info.firmware_version,
        Some("6.00.30.00".to_string())
    );
    assert_eq!(
        host.status
            .hardware_info
            .as_ref()
            .unwrap()
            .dmi_data
            .clone()
            .unwrap()
            .bios_version,
        "1.2.3".to_string()
    );
    assert!(
        !host
            .health_reports
            .merges
            .contains_key(HOST_FW_UPDATE_HEALTH_REPORT_SOURCE)
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_script_upgrade(pool: sqlx::PgPool) -> CarbideResult<()> {
    let (script, host_models) = script_setup();
    let mut config = get_config();
    config.host_models = host_models;

    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    // Update manager should notice that the host is underversioned, setting the request to update it
    update_manager.run_single_iteration().await.unwrap();

    // Check that we're properly marking it as upgrade needed
    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    // Now we want a tick of the state machine
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForScript { .. } = reprovision_state else {
        panic!("Not in WaitingForScript");
    };

    let mut script_connection = script
        .wait_until_started()
        .await
        .expect("wait for firmware script to validate its BMC IP and connect");

    // A fresh DoNothing proves the pending branch ran, rather than a skipped pass.
    let mut txn = env.pool.txn_begin().await?;
    db::machine::update_controller_state_outcome(
        &mut txn,
        &mh.host().id.into(),
        PersistentStateHandlerOutcome::Transition { source_ref: None },
    )
    .await?;
    txn.commit().await?;

    // The script shouldn't have completed yet, so the state machine running shouldn't change anything
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForScript { .. } = reprovision_state else {
        panic!("Not in WaitingForScript");
    };
    assert!(matches!(
        host.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::DoNothing { .. })
    ));

    tokio::time::timeout(Duration::from_secs(30), script_connection.write_all(b"\n"))
        .await
        .expect("firmware script release timed out")
        .expect("release firmware script");
    run_until_reprovision_state(&env, &mh, "CheckingFirmwareRepeatV2", |state| match state {
        HostReprovisionState::WaitingForScript { .. } => false,
        HostReprovisionState::CheckingFirmwareRepeatV2 { .. } => true,
        _ => panic!("unexpected state while waiting for script completion: {state:?}"),
    })
    .await;
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::CheckingFirmwareRepeatV2 { .. } = reprovision_state else {
        panic!("Not in CheckingFirmwareRepeat");
    };

    Ok(())
}

#[crate::sqlx_test]
async fn test_script_upgrade_failure(pool: sqlx::PgPool) -> CarbideResult<()> {
    let mut config = get_config();
    // Retry failed scripts immediately so the test reaches exhaustion without sleeping.
    config.firmware_global.host_firmware_upgrade_retry_interval = chrono::TimeDelta::zero();
    config.host_models = HashMap::from([(
        "1".to_string(),
        Firmware {
            vendor: bmc_vendor::BMCVendor::Dell,
            model: "PowerEdge R750".to_string(),
            explicit_start_needed: false,
            components: HashMap::from([(
                FirmwareComponentType::Bmc,
                FirmwareComponent {
                    current_version_reported_as: Some(Regex::new("^Installed-.*__iDRAC.").unwrap()),
                    preingest_upgrade_when_below: None,
                    version_format: None,
                    known_firmware: vec![FirmwareEntry::standard_script("1234", "/bin/false")],
                },
            )]),
            ordering: vec![FirmwareComponentType::Uefi, FirmwareComponentType::Bmc],
        },
    )]);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let mh = common::api_fixtures::create_managed_host(&env).await;

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    // Update manager should notice that the host is underversioned, setting the request to update it
    update_manager.run_single_iteration().await.unwrap();

    // Check that we're properly marking it as upgrade needed
    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    // Start the script without requeueing its completion before we inspect it.
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    // It should have started the script
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForScript { .. } = reprovision_state else {
        panic!("Not in WaitingForScript");
    };

    run_until_reprovision_state(&env, &mh, "FailedFirmwareUpgrade", |state| match state {
        HostReprovisionState::WaitingForScript { .. } => false,
        HostReprovisionState::FailedFirmwareUpgrade { .. } => true,
        _ => panic!(
            "machine {} left the script phase before FailedFirmwareUpgrade: {state:?}",
            mh.id
        ),
    })
    .await;
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade {
        report_time: Some(_),
        ..
    } = reprovision_state
    else {
        panic!("Expected FailedFirmwareUpgrade with a retry timestamp, got {reprovision_state:?}");
    };

    for retry_i in 1..=FirmwareGlobal::max_firmware_upgrade_retries_default() {
        env.run_machine_state_controller_iteration_no_requeue()
            .await;
        let host = mh.host().db_machine(&env.pool).await;

        assert!(host.host_reprovision_requested.is_some());
        let ManagedHostState::HostReprovision {
            reprovision_state,
            retry_count,
        } = host.current_state()
        else {
            panic!("Not in HostReprovision");
        };
        assert_eq!(*retry_count, retry_i);
        let HostReprovisionState::CheckingFirmwareV2 { .. } = reprovision_state else {
            panic!("Not in CheckingFirmware");
        };

        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        // It should have started the script
        let host = mh.host().db_machine(&env.pool).await;

        assert!(host.host_reprovision_requested.is_some());
        let ManagedHostState::HostReprovision {
            reprovision_state, ..
        } = host.current_state()
        else {
            panic!("Not in HostReprovision");
        };
        let HostReprovisionState::WaitingForScript { .. } = reprovision_state else {
            panic!("Not in WaitingForScript");
        };

        run_until_reprovision_state(&env, &mh, "FailedFirmwareUpgrade", |state| match state {
            HostReprovisionState::WaitingForScript { .. } => false,
            HostReprovisionState::FailedFirmwareUpgrade { .. } => true,
            _ => panic!(
                "machine {} left the script phase before FailedFirmwareUpgrade: {state:?}",
                mh.id
            ),
        })
        .await;
        let host = mh.host().db_machine(&env.pool).await;

        assert!(host.host_reprovision_requested.is_some());
        let ManagedHostState::HostReprovision {
            reprovision_state,
            retry_count,
        } = host.current_state()
        else {
            panic!("Not in HostReprovision");
        };
        assert_eq!(*retry_count, retry_i);
        let HostReprovisionState::FailedFirmwareUpgrade {
            report_time: Some(_),
            ..
        } = reprovision_state
        else {
            panic!(
                "Expected FailedFirmwareUpgrade with a retry timestamp, got {reprovision_state:?}"
            );
        };
    }

    // With no retry delay, this pass checks that the budget blocks another attempt.
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;

    assert!(
        matches!(
            &host.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::DoNothing { .. })
        ),
        "expected DoNothing after exhausting retries, got {:?}",
        host.controller_state_outcome
    );
    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state,
        retry_count,
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    assert_eq!(
        *retry_count,
        FirmwareGlobal::max_firmware_upgrade_retries_default()
    );
    let HostReprovisionState::FailedFirmwareUpgrade { .. } = reprovision_state else {
        panic!("Not in FailedFirmwareUpgrade");
    };

    // The machine with the exhausted retry budget surfaces on the update
    // manager's gauge rather than in per-pass logs.
    update_manager.run_single_iteration().await.unwrap();
    assert_eq!(
        env.test_meter
            .formatted_metric("carbide_exhausted_reprovision_retry_count")
            .unwrap(),
        "1"
    );

    Ok(())
}

/// A remote artifact that cannot be downloaded must surface on the machine: the request survives
/// while the download runs, and the failure becomes a FailedFirmwareUpgrade with the error as its
/// reason, so the retry budget applies instead of a silent loop from Ready.
#[crate::sqlx_test]
async fn test_artifact_download_failure_fails_upgrade(pool: sqlx::PgPool) -> CarbideResult<()> {
    let cache_dir = TempDir::with_prefix("test_artifact_download_failure").unwrap();
    let file_url = format!("file://{}", cache_dir.path().join("missing.bin").display());
    let missing_url = format!("{file_url}?sig=private-file-query#private-file-fragment");
    let mut entry = FirmwareEntry::standard("99.99.99.99");
    // Both URLs appear in the input catalog. Only the files[] URL is selected for download.
    entry.url = Some("https://private-user:private-password@firmware.invalid/fw.bin?sig=private-query#private-fragment".into());
    entry.files = vec![FirmwareFileArtifact {
        filename: None,
        url: Some(missing_url),
        sha256: String::new(),
    }];

    let mut config = get_config();
    config.firmware_global.firmware_download_cache_directory = cache_dir.path().join("cache");
    config.host_models = HashMap::from([(
        "1".to_string(),
        Firmware {
            vendor: bmc_vendor::BMCVendor::Dell,
            model: "PowerEdge R750".to_string(),
            explicit_start_needed: false,
            components: HashMap::from([(
                FirmwareComponentType::Bmc,
                FirmwareComponent {
                    current_version_reported_as: Some(Regex::new("^Installed-.*__iDRAC.").unwrap()),
                    preingest_upgrade_when_below: None,
                    version_format: None,
                    known_firmware: vec![entry],
                },
            )]),
            ordering: vec![FirmwareComponentType::Bmc],
        },
    )]);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    // Capture both the catalog decision and the controller's download through failure.
    let (guard, read_logs) = carbide_instrument::testing::capture_logs_on_current_thread();
    update_manager.run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration().await;

    // The request remains on the host while the download runs.
    let host = mh.host().db_machine(&env.pool).await;
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
    assert!(host.host_reprovision_requested.is_some());
    let Some(PersistentStateHandlerOutcome::Wait { reason, .. }) = &host.controller_state_outcome
    else {
        panic!(
            "expected a Wait outcome, got {:?}",
            host.controller_state_outcome
        );
    };
    assert!(
        reason.contains("missing.bin") && !reason.contains("private-"),
        "{reason}"
    );

    // The background download fails within milliseconds, but keep running passes until one
    // records it so a slow runner cannot fail the test; the limit keeps it from hanging.
    let mut failed_host = None;
    for _ in 0..50 {
        sleep(Duration::from_millis(100)).await;
        env.run_machine_state_controller_iteration().await;
        let host = mh.host().db_machine(&env.pool).await;
        if host.current_state() != &ManagedHostState::Ready {
            failed_host = Some(host);
            break;
        }
    }
    let host = failed_host.expect("the download failure was never recorded on the machine");
    assert!(host.host_reprovision_requested.is_some());
    let ManagedHostState::HostReprovision {
        reprovision_state:
            HostReprovisionState::FailedFirmwareUpgrade {
                firmware_type,
                reason: Some(reason),
                ..
            },
        retry_count: 0,
    } = host.current_state()
    else {
        panic!(
            "expected FailedFirmwareUpgrade, got {:?}",
            host.current_state()
        );
    };
    assert_eq!(firmware_type, &FirmwareComponentType::Bmc);
    assert!(
        reason.contains("could not be downloaded")
            && reason.contains("missing.bin")
            && !reason.contains("private-"),
        "{reason}"
    );
    assert!(
        host.health_reports
            .merges
            .contains_key(HOST_FW_UPDATE_HEALTH_REPORT_SOURCE)
    );

    drop(guard);
    let logs = read_logs();
    let install = logs
        .iter()
        .find(|log| log.message == "Installing firmware")
        .expect("the first pass should report the selected firmware");
    assert_eq!(
        install.field("machine_id"),
        Some(mh.id.to_string().as_str())
    );
    assert_eq!(install.field("final_version"), Some("99.99.99.99"));
    assert_eq!(install.field("firmware_number"), Some("0"));
    assert_eq!(install.field("firmware_type"), Some("BMC"));
    let address = host.status.bmc_info.ip_addr().unwrap().to_string();
    assert_eq!(install.field("bmc_ip_address"), Some(address.as_str()));
    // The absence check below must cover both the catalog and the worker that fetched the file.
    assert!(logs.iter().any(|log| log.message == "Firmware config now"));
    let completed = logs
        .iter()
        .find(|log| log.metadata_name == "firmware_download_finished")
        .expect("the failed download should emit its completion event");
    assert_eq!(completed.field("url"), Some(file_url.as_str()));
    for log in &logs {
        assert!(!format!("{log:?}").contains("private-"), "{log:?}");
    }

    Ok(())
}

#[crate::sqlx_test]
async fn test_explicit_update(pool: sqlx::PgPool) -> CarbideResult<()> {
    let mut config = common::api_fixtures::get_config();
    config
        .host_models
        .get_mut("1")
        .unwrap()
        .explicit_start_needed = true;

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let _segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );

    // A tick of the state machine, but we don't start anything yet and it's still in ready
    update_manager.run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration().await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::Ready = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };

    // Start time in the future
    db::machine::update_firmware_update_time_window_start_end(
        &[mh.id],
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(100))
            .unwrap(),
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(101))
            .unwrap(),
        &mut txn,
    )
    .await?;
    txn.commit().await.unwrap();

    // Still doesn't start
    update_manager.run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration().await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::Ready = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };

    // End time in the past
    db::machine::update_firmware_update_time_window_start_end(
        &[mh.id],
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(-100))
            .unwrap(),
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(-99))
            .unwrap(),
        &mut txn,
    )
    .await?;
    txn.commit().await.unwrap();

    // Still doesn't start
    update_manager.run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration().await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let ManagedHostState::Ready = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };

    // Now a start and end around us
    db::machine::update_firmware_update_time_window_start_end(
        &[mh.id],
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(-100))
            .unwrap(),
        chrono::Utc::now()
            .checked_add_signed(chrono::TimeDelta::seconds(100))
            .unwrap(),
        &mut txn,
    )
    .await?;
    txn.commit().await.unwrap();

    // Now it should start
    update_manager.run_single_iteration().await.unwrap();
    env.run_machine_state_controller_iteration().await;
    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision { .. } = host.state.clone().value else {
        panic!("Unexpected state {:?}", host.state);
    };

    // That's sufficient to check the differences in this path
    Ok(())
}

#[crate::sqlx_test]
async fn test_manual_firmware_upgrade_workflow(pool: sqlx::PgPool) -> CarbideResult<()> {
    // create an env with requires_manual_upgrade = true
    let mut config = common::api_fixtures::get_config();
    config.firmware_global.requires_manual_upgrade = true;
    config.bom_validation.enabled = false;
    config.machine_validation_config.enabled = false;
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;

    // create a gb200
    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    env.redfish_sim.set_firmware_upload_delay(Duration::ZERO);

    // Create and start an update manager
    let update_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    update_manager.run_single_iteration().await?;

    // verify reprovision was requested
    let host = mh.host().db_machine(&env.pool).await;
    assert!(host.host_reprovision_requested.is_some());

    // state machine iteration
    // Ready -> WaitingForManualUpgrade
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::WaitingForManualUpgrade { .. },
                ..
            }
        ),
        "Machine should still be in HostReprovision::WaitingForManualUpgrade"
    );

    // multiple state machine iterations
    // should stay in WaitingForManualUpgrade
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::WaitingForManualUpgrade { .. },
                ..
            }
        ),
        "Machine should still be in HostReprovision::WaitingForManualUpgrade"
    );

    // Mark manual upgrade as complete
    db::host_machine_update::set_manual_firmware_upgrade_completed(&mut txn, &mh.host().id).await?;
    txn.commit().await.unwrap();

    // state machine iteration
    // WaitingForManualUpgrade -> CheckingFirmwareRepeat
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.manual_firmware_upgrade_completed.is_some());

    assert!(
        matches!(
            host.current_state(),
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::CheckingFirmwareRepeatV2 { .. },
                ..
            }
        ),
        "Machine should be in HostReprovision::CheckingFirmwareRepeat"
    );

    // CheckingFirmwareRepeat -> WaitingForUpload
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    run_until_firmware_upgrade_started(&env, &mh, FirmwareComponentType::Uefi, 0).await;

    // WaitingForFirmwareUpgrade -> ResetForNewFirmware
    env.run_machine_state_controller_iteration_no_requeue()
        .await;

    // ResetForNewFirmware -> NewFirmwareReportedWait
    env.run_machine_state_controller_iteration().await;

    // "Site explorer" pass
    let mut txn = env.pool.txn_begin().await.unwrap();
    let endpoints = db::explored_endpoints::find_by_ips(
        txn.as_mut(),
        vec![host.status.bmc_info.ip_addr().unwrap()],
    )
    .await
    .unwrap();
    let mut endpoint = endpoints.into_iter().next().unwrap();
    endpoint.report.service[0].inventories[0].version = Some("6.00.30.00".to_string());
    endpoint.report.service[0].inventories[1].version = Some("1.13.2".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Uefi, "1.13.2".to_string());
    endpoint
        .report
        .versions
        .insert(FirmwareComponentType::Bmc, "6.00.30.00".to_string());
    assert_eq!(
        db::explored_endpoints::try_update(
            host.status.bmc_info.ip_addr().unwrap(),
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await.unwrap();

    // NewFirmwareReportedWait -> CheckingFirmwareRepeat
    env.run_machine_state_controller_iteration().await;

    // CheckingFirmwareRepeat -> WaitingForLockdown
    env.run_machine_state_controller_iteration().await;

    // WaitingForLockdown -> BomValidating
    env.run_machine_state_controller_iteration().await;

    // BomValidating -> Validation (RebootHost)
    env.run_machine_state_controller_iteration().await;

    // Validation (RebootHost) -> Validation (MachineValidating)
    env.run_machine_state_controller_iteration().await;

    // reboot makes it move forward from MachineValidating
    common::api_fixtures::reboot_completed(&env, mh.host().id).await;

    // Validation (MachineValidating) -> HostInit
    env.run_machine_state_controller_iteration().await;

    // HostInit -> Ready
    env.run_machine_state_controller_iteration().await;

    // assert manual_firmware_upgrade_completed is cleared
    let host = mh.host().db_machine(&env.pool).await;

    assert!(host.manual_firmware_upgrade_completed.is_none());
    assert_eq!(host.current_state(), &ManagedHostState::Ready);

    Ok(())
}

/// A drive component is upgraded only through Scout. Without a script URL or a
/// packaged script it stops with an error and never falls back to the Redfish
/// upload the same entry would take as another component.
#[crate::sqlx_test]
async fn test_drive_without_scout_script_errors_instead_of_redfish_upload(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let model = model::firmware::DriveModel::new("KCD8DPUG15T3").unwrap();
    let drive = FirmwareComponentType::Drive { model };
    let mut config = get_config();
    config.host_models = HashMap::from([(
        "1".to_string(),
        Firmware {
            vendor: bmc_vendor::BMCVendor::Dell,
            model: "PowerEdge R750".to_string(),
            explicit_start_needed: false,
            components: HashMap::from([(
                drive,
                FirmwareComponent {
                    current_version_reported_as: Some(Regex::new("^Drive_KCD8DPUG15T3_").unwrap()),
                    preingest_upgrade_when_below: None,
                    version_format: None,
                    known_firmware: vec![FirmwareEntry::standard("1XET7107")],
                },
            )]),
            ordering: vec![drive],
        },
    )]);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let address = host.status.bmc_info.ip_addr().unwrap();
    let mut endpoint = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![address])
        .await
        .unwrap()
        .remove(0);
    endpoint.report.service[0]
        .inventories
        .push(model::site_explorer::Inventory {
            id: "Drive_KCD8DPUG15T3_drive_bay_0".to_string(),
            version: Some("1XET7106".to_string()),
            ..Default::default()
        });
    assert_eq!(
        db::explored_endpoints::try_update(
            address,
            endpoint.report_version,
            &endpoint.report,
            false,
            &mut txn,
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    let checking = HostReprovisionState::CheckingFirmwareV2 {
        firmware_type: None,
        firmware_number: None,
    };
    let state = ManagedHostState::HostReprovision {
        reprovision_state: checking.clone(),
        retry_count: 0,
    };
    db::machine::advance(&host, &mut txn, &state, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision: {:?}", host.current_state());
    };
    assert_eq!(reprovision_state, &checking);
    let Some(PersistentStateHandlerOutcome::Error { err, .. }) = &host.controller_state_outcome
    else {
        panic!(
            "expected an Error outcome, got {:?}",
            host.controller_state_outcome
        );
    };
    assert!(
        err.contains("no scout firmware script for drive model KCD8DPUG15T3"),
        "{err}"
    );

    Ok(())
}

/// Helper: set `host` to WaitingForScoutUpgrade with the given deadline and result.
async fn put_in_waiting_for_scout_upgrade(
    env: &common::api_fixtures::TestEnv,
    host: &common::api_fixtures::test_machine::TestMachine<StableHostMachineId>,
    deadline: chrono::DateTime<chrono::Utc>,
    power_drains_needed: Option<u32>,
    result: Option<model::machine::ScoutUpgradeResult>,
) {
    let mut txn = env.pool.txn_begin().await.unwrap();
    let machine = host.db_machine(&mut txn).await;
    let state = ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: "scout-upgrade-task-id".to_string(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".to_string(),
            power_drains_needed,
            started_at: chrono::Utc::now(),
            deadline,
            delivered_at: Some(chrono::Utc::now()),
            task_json:
                r#"{"script":{"url":"https://images.example/private-script?signature=scout-test-only"}}"#.into(),
            result: result.map(Box::new),
        },
        retry_count: 0,
    };
    db::machine::advance(&machine, &mut txn, &state, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

async fn put_in_new_firmware_reported_wait(
    env: &TestEnv,
    mh: &TestManagedHost,
    previous_reset_time: i64,
    reset_retry_count: u32,
) {
    let mut txn = env.pool.txn_begin().await.unwrap();
    let machine = mh.host().db_machine(&mut txn).await;
    let state = ManagedHostState::HostReprovision {
        reprovision_state: HostReprovisionState::NewFirmwareReportedWait {
            firmware_type: FirmwareComponentType::Uefi,
            firmware_number: Some(0),
            final_version: "1.13.2".to_string(),
            previous_reset_time: Some(previous_reset_time),
            reset_retry_count,
        },
        retry_count: 0,
    };
    db::machine::advance(&machine, &mut txn, &state, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

#[crate::sqlx_test]
async fn test_new_firmware_reported_wait_retries_reset_after_timeout(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    put_in_new_firmware_reported_wait(&env, &mh, chrono::Utc::now().timestamp() - 31 * 60, 0).await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::NewFirmwareReportedWait {
        reset_retry_count, ..
    } = reprovision_state
    else {
        panic!("expected NewFirmwareReportedWait, got {reprovision_state:?}");
    };
    assert_eq!(*reset_retry_count, 1);

    Ok(())
}

#[crate::sqlx_test]
async fn test_new_firmware_reported_wait_fails_after_reset_retry_limit(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    put_in_new_firmware_reported_wait(
        &env,
        &mh,
        chrono::Utc::now().timestamp() - 31 * 60,
        MAX_NEW_FIRMWARE_REPORTED_RESET_RETRIES,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    let reason = reason.as_deref().unwrap_or_default();
    assert!(
        reason.contains("firmware version did not converge after completed update"),
        "unexpected reason: {reason}",
    );
    assert!(
        reason.contains("expected 1.13.2"),
        "unexpected reason: {reason}",
    );
    assert!(reason.contains("1.12.0"), "unexpected reason: {reason}",);

    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_scout_upgrade_success_transitions_to_reset_for_new_firmware(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    put_in_waiting_for_scout_upgrade(
        &env,
        &mh.host(),
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        Some(1),
        Some(model::machine::ScoutUpgradeResult {
            success: true,
            exit_code: 0,
            stdout: "ok".to_string(),
            stderr: String::new(),
            // A staging cleanup diagnostic still describes a successful script.
            error: "could not remove staged inputs".into(),
        }),
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::ResetForNewFirmware {
        power_drains_needed,
        ..
    } = reprovision_state
    else {
        panic!("expected ResetForNewFirmware, got {reprovision_state:?}");
    };
    assert_eq!(*power_drains_needed, Some(1));

    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_scout_upgrade_failure_uses_error_as_reason(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    put_in_waiting_for_scout_upgrade(
        &env,
        &mh.host(),
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        None,
        Some(model::machine::ScoutUpgradeResult {
            success: false,
            exit_code: 1,
            stdout: String::new(),
            stderr: String::new(),
            error: "boom".to_string(),
        }),
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert_eq!(reason.as_deref(), Some("boom"));

    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_scout_upgrade_failure_without_error_uses_exit_code(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    put_in_waiting_for_scout_upgrade(
        &env,
        &mh.host(),
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        None,
        Some(model::machine::ScoutUpgradeResult {
            success: false,
            exit_code: 7,
            stdout: String::new(),
            stderr: String::new(),
            error: String::new(),
        }),
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert_eq!(
        reason.as_deref(),
        Some("scout upgrade failed with exit code 7"),
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_scout_upgrade_past_deadline_times_out(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    put_in_waiting_for_scout_upgrade(
        &env,
        &mh.host(),
        chrono::Utc::now() - chrono::TimeDelta::minutes(1),
        None,
        None,
    )
    .await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::FailedFirmwareUpgrade { reason, .. } = reprovision_state else {
        panic!("expected FailedFirmwareUpgrade, got {reprovision_state:?}");
    };
    assert!(
        reason
            .as_deref()
            .is_some_and(|r| r.starts_with("scout firmware upgrade completion report missing")),
        "unexpected reason: {reason:?}",
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_waiting_for_scout_upgrade_before_deadline_waits(
    pool: sqlx::PgPool,
) -> CarbideResult<()> {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;

    put_in_waiting_for_scout_upgrade(
        &env,
        &mh.host(),
        chrono::Utc::now() + chrono::TimeDelta::minutes(60),
        None,
        None,
    )
    .await;

    // An unchanged pending state also survives a failed or skipped iteration.
    let mut txn = env.pool.txn_begin().await?;
    db::machine::update_controller_state_outcome(
        &mut txn,
        &mh.host().id.into(),
        PersistentStateHandlerOutcome::Transition { source_ref: None },
    )
    .await?;
    txn.commit().await?;

    // Capture the same state field operators see on the machine handler's span.
    let log = tempfile::NamedTempFile::new().unwrap();
    carbide_instrument::testing::keep_callsites_enabled();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("carbide_machine_controller::handler=info")
        .with_ansi(false)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
        .with_writer(log.reopen().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let ManagedHostState::HostReprovision {
        reprovision_state, ..
    } = host.current_state()
    else {
        panic!("Not in HostReprovision");
    };
    let HostReprovisionState::WaitingForScoutUpgrade {
        task_json,
        result: None,
        ..
    } = reprovision_state
    else {
        panic!("expected Scout task to remain pending, got {reprovision_state:?}");
    };
    assert!(matches!(
        host.controller_state_outcome,
        Some(PersistentStateHandlerOutcome::DoNothing { .. })
    ));
    assert!(task_json.contains("private-script?signature=scout-test-only"));

    let spans = fs::read_to_string(log.path()).unwrap();
    let waiting = spans
        .lines()
        .find(|line| line.contains("handle_object_state") && line.contains("scout-upgrade-task-id"))
        .expect("machine handler span with the queued Scout task ID");
    assert!(waiting.contains("WaitingForScoutUpgrade"));
    assert!(!waiting.contains("private-script"));
    assert!(!waiting.contains("scout-test-only"));
    Ok(())
}
