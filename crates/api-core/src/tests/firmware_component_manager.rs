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

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carbide_rack_controller::firmware_object::FirmwareObjectFetcher;
use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, Credentials};
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use component_manager::component_common::ComponentPowerStateResult;
use component_manager::compute_tray_manager::{
    Backend, ComputeTrayEndpoint, ComputeTrayFirmwareUpdateStatus, ComputeTrayManager,
    ComputeTrayResult,
};
use component_manager::error::ComponentManagerError;
use component_manager::mock::{MockComputeTrayManager, MockNvSwitchManager, MockPowerShelfManager};
use component_manager::nv_switch_manager::{
    ConfigureSwitchCertificateJobStatus, NvSwitchManager, SwitchComponentResult, SwitchEndpoint,
    SwitchFirmwareUpdateStatus, SwitchSlotAndTrayResult,
};
use component_manager::power_shelf_manager::{
    PowerShelfComponentResult, PowerShelfEndpoint, PowerShelfFirmwareUpdateStatus,
    PowerShelfFirmwareVersions, PowerShelfManager,
};
use component_manager::types::FirmwareUpdateOptions;
use db::TransactionVending as _;
use mac_address::MacAddress;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::component_manager::{ComputeTrayComponent, PowerAction};
use model::expected_machine::ExpectedMachine;
use model::expected_power_shelf::ExpectedPowerShelf;
use model::expected_rack::ExpectedRack;
use model::expected_switch::ExpectedSwitch;
use model::power_shelf::{NewPowerShelf, PowerShelfConfig};
use model::rack::{MaintenanceActivity, RackConfig, RackState};
use model::rack_type::RackFirmwareObjectConfig;
use model::switch::{NewSwitch, SwitchConfig};
use model::test_support::HardwareInfoTemplate;
use rpc::forge as rpc;
use tonic::Request;

use crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_managed_host_with_hardware_info_template,
    create_test_env_with_overrides, get_config_with_rack_profiles,
};

#[derive(Debug, Default)]
struct RecordingComputeTrayManager {
    backend: Backend,
    inner: MockComputeTrayManager,
    firmware_update_options: Mutex<Vec<FirmwareUpdateOptions>>,
    target_versions: Mutex<Vec<String>>,
    submitted_credentials: Mutex<Vec<Credentials>>,
}

impl RecordingComputeTrayManager {
    fn clear_firmware_update_options(&self) {
        self.firmware_update_options.lock().unwrap().clear();
    }

    fn firmware_update_options(&self) -> Vec<FirmwareUpdateOptions> {
        self.firmware_update_options.lock().unwrap().clone()
    }

    fn target_versions(&self) -> Vec<String> {
        self.target_versions.lock().unwrap().clone()
    }
}

#[async_trait]
impl ComputeTrayManager for RecordingComputeTrayManager {
    fn name(&self) -> &str {
        "recording-compute-tray-manager"
    }

    fn backend(&self) -> Backend {
        self.backend
    }

    async fn power_control(
        &self,
        endpoints: &[ComputeTrayEndpoint],
        action: PowerAction,
    ) -> Result<Vec<ComputeTrayResult>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.bmc_credentials.clone()));
        self.inner.power_control(endpoints, action).await
    }

    async fn update_firmware(
        &self,
        endpoints: &[ComputeTrayEndpoint],
        target_version: &str,
        components: &[ComputeTrayComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<ComputeTrayResult>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.bmc_credentials.clone()));

        self.firmware_update_options
            .lock()
            .unwrap()
            .push(options.clone());

        self.target_versions
            .lock()
            .unwrap()
            .push(target_version.to_owned());

        self.inner
            .update_firmware(endpoints, target_version, components, options)
            .await
    }

    async fn get_firmware_status(
        &self,
        endpoints: &[ComputeTrayEndpoint],
    ) -> Result<Vec<ComputeTrayFirmwareUpdateStatus>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.bmc_credentials.clone()));
        self.inner.get_firmware_status(endpoints).await
    }

    async fn list_firmware_bundles(&self) -> Result<Vec<String>, ComponentManagerError> {
        self.inner.list_firmware_bundles().await
    }
}

#[derive(Debug, Default)]
struct RecordingNvSwitchManager {
    inner: MockNvSwitchManager,
    target_versions: Mutex<Vec<String>>,
    non_rms: Mutex<bool>,
    submitted_credentials: Mutex<Vec<Credentials>>,
}

#[async_trait]
impl NvSwitchManager for RecordingNvSwitchManager {
    fn name(&self) -> &str {
        "recording-nv-switch-manager"
    }

    fn supports_firmware_object_json(&self) -> bool {
        !*self.non_rms.lock().unwrap()
    }

    async fn power_control(
        &self,
        endpoints: &[SwitchEndpoint],
        action: PowerAction,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError> {
        self.submitted_credentials.lock().unwrap().extend(
            endpoints
                .iter()
                .flat_map(|ep| [ep.bmc_credentials.clone(), ep.nvos_credentials.clone()]),
        );
        self.inner.power_control(endpoints, action).await
    }

    async fn queue_firmware_updates(
        &self,
        endpoints: &[SwitchEndpoint],
        target_version: &str,
        components: &[model::component_manager::NvSwitchComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<SwitchComponentResult>, ComponentManagerError> {
        self.submitted_credentials.lock().unwrap().extend(
            endpoints
                .iter()
                .flat_map(|ep| [ep.bmc_credentials.clone(), ep.nvos_credentials.clone()]),
        );

        self.target_versions
            .lock()
            .unwrap()
            .push(target_version.to_owned());

        self.inner
            .queue_firmware_updates(endpoints, target_version, components, options)
            .await
    }

    async fn get_firmware_status(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchFirmwareUpdateStatus>, ComponentManagerError> {
        self.submitted_credentials.lock().unwrap().extend(
            endpoints
                .iter()
                .flat_map(|ep| [ep.bmc_credentials.clone(), ep.nvos_credentials.clone()]),
        );
        self.inner.get_firmware_status(endpoints).await
    }

    async fn list_firmware_bundles(&self) -> Result<Vec<String>, ComponentManagerError> {
        self.inner.list_firmware_bundles().await
    }

    async fn get_slot_and_tray(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<SwitchSlotAndTrayResult>, ComponentManagerError> {
        self.inner.get_slot_and_tray(endpoints).await
    }

    async fn get_power_state(
        &self,
        endpoints: &[SwitchEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError> {
        self.inner.get_power_state(endpoints).await
    }

    async fn configure_switch_certificate(
        &self,
        endpoint: &SwitchEndpoint,
        domain_name: Option<&str>,
        services: Option<&[i32]>,
    ) -> Result<String, ComponentManagerError> {
        self.inner
            .configure_switch_certificate(endpoint, domain_name, services)
            .await
    }

    async fn get_configure_switch_certificate_job_status(
        &self,
        job_id: &str,
    ) -> Result<ConfigureSwitchCertificateJobStatus, ComponentManagerError> {
        self.inner
            .get_configure_switch_certificate_job_status(job_id)
            .await
    }
}

#[derive(Debug, Default)]
struct RecordingPowerShelfManager {
    inner: MockPowerShelfManager,
    target_versions: Mutex<Vec<String>>,
    submitted_credentials: Mutex<Vec<Credentials>>,
}

#[async_trait]
impl PowerShelfManager for RecordingPowerShelfManager {
    fn name(&self) -> &str {
        "recording-power-shelf-manager"
    }

    fn supports_firmware_object_json(&self) -> bool {
        true
    }

    async fn power_control(
        &self,
        endpoints: &[PowerShelfEndpoint],
        action: PowerAction,
    ) -> Result<Vec<PowerShelfComponentResult>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.pmc_credentials.clone()));
        self.inner.power_control(endpoints, action).await
    }

    async fn update_firmware(
        &self,
        endpoints: &[PowerShelfEndpoint],
        target_version: &str,
        components: &[model::component_manager::PowerShelfComponent],
        options: &FirmwareUpdateOptions,
    ) -> Result<Vec<PowerShelfComponentResult>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.pmc_credentials.clone()));

        self.target_versions
            .lock()
            .unwrap()
            .push(target_version.to_owned());

        self.inner
            .update_firmware(endpoints, target_version, components, options)
            .await
    }

    async fn get_firmware_status(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<PowerShelfFirmwareUpdateStatus>, ComponentManagerError> {
        self.submitted_credentials
            .lock()
            .unwrap()
            .extend(endpoints.iter().map(|ep| ep.pmc_credentials.clone()));
        self.inner.get_firmware_status(endpoints).await
    }

    async fn list_firmware(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<PowerShelfFirmwareVersions>, ComponentManagerError> {
        self.inner.list_firmware(endpoints).await
    }

    async fn get_power_state(
        &self,
        endpoints: &[PowerShelfEndpoint],
    ) -> Result<Vec<ComponentPowerStateResult>, ComponentManagerError> {
        self.inner.get_power_state(endpoints).await
    }
}

#[derive(Debug)]
struct StaticFirmwareObjectFetcher {
    response: Mutex<Result<String, String>>,
    requested_urls: Mutex<Vec<String>>,
}

#[async_trait]
impl FirmwareObjectFetcher for StaticFirmwareObjectFetcher {
    async fn fetch(&self, url: &str, _timeout: std::time::Duration) -> Result<String, String> {
        self.requested_urls.lock().unwrap().push(url.to_owned());
        self.response.lock().unwrap().clone()
    }
}

#[crate::sqlx_test]
async fn compute_tray_direct_dispatch_forwards_force_update(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let compute_tray_manager = Arc::new(RecordingComputeTrayManager::default());
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            compute_tray_manager: Some(compute_tray_manager.clone()),
            ..Default::default()
        },
    )
    .await;
    let managed_host = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(GB200_COMPUTE_TRAY_1_INFO_JSON),
    )
    .await;
    compute_tray_manager.clear_firmware_update_options();

    for force_update in [false, true] {
        let response = crate::handlers::component_manager::update_component_firmware(
            &env.api,
            Request::new(rpc::UpdateComponentFirmwareRequest {
                target_version: r#"{"Id":"test-firmware"}"#.to_string(),
                access_token: Some("test-token".to_owned()),
                force_update,
                bypass_state_controller: true,
                credential_overrides: None,
                target: Some(
                    rpc::update_component_firmware_request::Target::ComputeTrays(
                        rpc::UpdateComputeTrayFirmwareTarget {
                            machine_ids: Some(::rpc::common::HostMachineIdList {
                                machine_ids: vec![managed_host.id.into()],
                            }),
                            bmc_macs: None,
                            components: vec![],
                        },
                    ),
                ),
            }),
        )
        .await?
        .into_inner();

        assert_eq!(response.results.len(), 1);
        assert_eq!(
            response.results[0].status,
            rpc::ComponentManagerStatusCode::Success as i32,
        );
    }

    let options = compute_tray_manager.firmware_update_options();
    assert_eq!(
        options
            .iter()
            .map(|options| options.force_update)
            .collect::<Vec<_>>(),
        vec![false, true],
    );

    assert_eq!(
        options
            .iter()
            .map(|options| options.access_token.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("test-token"), Some("test-token")],
    );

    assert_eq!(
        compute_tray_manager.target_versions(),
        vec![r#"{"Id":"test-firmware"}"#, r#"{"Id":"test-firmware"}"#,]
    );

    Ok(())
}

const FIRMWARE_OBJECT: &str = r#"{"Id":"desired-rack-firmware"}"#;
const FIRMWARE_OBJECT_URL: &str = "https://firmware.example.test/rack.json";

struct FirmwareObjectFixture {
    domain_id: carbide_uuid::nvlink::NvLinkDomainId,
    env: TestEnv,
    fetcher: Arc<StaticFirmwareObjectFetcher>,
    compute_tray_manager: Arc<RecordingComputeTrayManager>,
    nv_switch_manager: Arc<RecordingNvSwitchManager>,
    power_shelf_manager: Arc<RecordingPowerShelfManager>,
    rack_id: RackId,
    switch_id: SwitchId,
    power_shelf_id: PowerShelfId,
    machine_id: HostMachineId,
}

async fn create_firmware_object_fixture(
    pool: sqlx::PgPool,
) -> Result<FirmwareObjectFixture, Box<dyn std::error::Error>> {
    create_firmware_object_fixture_with_compute_backend(pool, Backend::Rms).await
}

async fn create_firmware_object_fixture_with_compute_backend(
    pool: sqlx::PgPool,
    backend: Backend,
) -> Result<FirmwareObjectFixture, Box<dyn std::error::Error>> {
    let fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Ok(FIRMWARE_OBJECT.to_owned())),
        requested_urls: Mutex::new(Vec::new()),
    });

    let compute_tray_manager = Arc::new(RecordingComputeTrayManager {
        backend,
        ..Default::default()
    });
    let nv_switch_manager = Arc::new(RecordingNvSwitchManager::default());
    let power_shelf_manager = Arc::new(RecordingPowerShelfManager::default());
    let mut config = get_config_with_rack_profiles();
    let profile_without_source = config.rack_profiles.rack_profiles["NVL72"].clone();

    config
        .rack_profiles
        .rack_profiles
        .insert("NVL72_NO_SOURCE".to_owned(), profile_without_source);

    let profile = config.rack_profiles.rack_profiles.get_mut("NVL72").unwrap();

    profile.firmware_object = Some(RackFirmwareObjectConfig {
        url: FIRMWARE_OBJECT_URL.parse()?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(7),
    });

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            compute_tray_manager: Some(compute_tray_manager.clone()),
            compute_tray_use_state_controller: Some(true),
            nv_switch_manager: Some(nv_switch_manager.clone()),
            power_shelf_manager: Some(power_shelf_manager.clone()),
            firmware_object_fetcher: Some(fetcher.clone()),
            ..Default::default()
        },
    )
    .await;

    let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
    let switch_id = SwitchId::from(uuid::Uuid::new_v4());
    let power_shelf_id = PowerShelfId::from(uuid::Uuid::new_v4());
    let switch_bmc_mac = "02:00:00:00:00:01".parse::<MacAddress>()?;
    let power_shelf_bmc_mac = "02:00:00:00:00:02".parse::<MacAddress>()?;

    let mut txn = pool.txn_begin().await?;

    db::rack::create(
        txn.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;

    sqlx::query("UPDATE racks SET controller_state = $1 WHERE id = $2")
        .bind(serde_json::to_value(RackState::Ready)?)
        .bind(&rack_id)
        .execute(txn.as_mut())
        .await?;

    db::expected_switch::create(
        &mut txn,
        ExpectedSwitch {
            bmc_mac_address: switch_bmc_mac,
            serial_number: "rack-switch".to_owned(),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;

    db::switch::create(
        txn.as_mut(),
        &NewSwitch {
            id: switch_id,
            config: SwitchConfig {
                name: "rack-switch".to_owned(),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: Some(switch_bmc_mac),
            metadata: None,
            rack_id: Some(rack_id.clone()),
            slot_number: Some(0),
            tray_index: Some(0),
        },
    )
    .await?;

    db::expected_power_shelf::create(
        txn.as_mut(),
        ExpectedPowerShelf {
            bmc_mac_address: power_shelf_bmc_mac,
            serial_number: "rack-power-shelf".to_owned(),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;

    db::power_shelf::create(
        txn.as_mut(),
        &NewPowerShelf {
            id: power_shelf_id,
            config: PowerShelfConfig {
                name: "rack-power-shelf".to_owned(),
                capacity: None,
                voltage: None,
            },
            bmc_mac_address: Some(power_shelf_bmc_mac),
            metadata: None,
            rack_id: Some(rack_id.clone()),
        },
    )
    .await?;

    sqlx::query(
        "INSERT INTO expected_rack_groups (rack_group_id, topology, racks) VALUES ($1, 'test', $2)",
    )
    .bind(format!("firmware-{rack_id}"))
    .bind(serde_json::json!([{"rack_id": rack_id, "members": []}]))
    .execute(&mut *txn)
    .await?;
    let domain_id = carbide_uuid::nvlink::NvLinkDomainId::new(uuid::Uuid::new_v4().to_string());
    db::nvlink_domain::lifecycle::create(
        &mut txn,
        &model::nvlink_domain::NvLinkDomain {
            id: domain_id.clone(),
            rack_group_id: format!("firmware-{rack_id}").parse()?,
            name: None,
            members: vec![model::nvlink_domain::NvLinkDomainMember {
                rack_index: 0,
                slot_index: 1,
                component_type: model::nvlink_domain::NvLinkDomainMemberType::Compute,
            }],
        },
    )
    .await?;
    sqlx::query("UPDATE nvlink_domains SET controller_state = $2 WHERE id = $1")
        .bind(&domain_id)
        .bind(serde_json::to_value(
            model::nvlink_domain::NvLinkDomainState::Ready,
        )?)
        .execute(&mut *txn)
        .await?;
    txn.commit().await?;

    let managed_host = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(GB200_COMPUTE_TRAY_1_INFO_JSON),
    )
    .await;

    sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
        .bind(&rack_id)
        .bind(managed_host.id)
        .execute(&pool)
        .await?;

    Ok(FirmwareObjectFixture {
        domain_id,
        env,
        fetcher,
        compute_tray_manager,
        nv_switch_manager,
        power_shelf_manager,
        rack_id,
        switch_id,
        power_shelf_id,
        machine_id: managed_host.id.into(),
    })
}

fn switch_request(
    switch_id: SwitchId,
    bypass: bool,
) -> Request<rpc::UpdateComponentFirmwareRequest> {
    Request::new(rpc::UpdateComponentFirmwareRequest {
        bypass_state_controller: bypass,
        target: Some(rpc::update_component_firmware_request::Target::Switches(
            rpc::UpdateSwitchFirmwareTarget {
                switch_ids: Some(rpc::SwitchIdList {
                    ids: vec![switch_id],
                }),
                bmc_macs: None,
                components: vec![],
            },
        )),
        ..Default::default()
    })
}

fn compute_request(
    machine_id: HostMachineId,
    bypass: bool,
) -> Request<rpc::UpdateComponentFirmwareRequest> {
    Request::new(rpc::UpdateComponentFirmwareRequest {
        bypass_state_controller: bypass,
        target: Some(
            rpc::update_component_firmware_request::Target::ComputeTrays(
                rpc::UpdateComputeTrayFirmwareTarget {
                    machine_ids: Some(::rpc::common::HostMachineIdList {
                        machine_ids: vec![machine_id],
                    }),
                    bmc_macs: None,
                    components: vec![],
                },
            ),
        ),
        ..Default::default()
    })
}

fn power_shelf_request(
    power_shelf_id: PowerShelfId,
    bypass: bool,
) -> Request<rpc::UpdateComponentFirmwareRequest> {
    Request::new(rpc::UpdateComponentFirmwareRequest {
        bypass_state_controller: bypass,
        target: Some(
            rpc::update_component_firmware_request::Target::PowerShelves(
                rpc::UpdatePowerShelfFirmwareTarget {
                    power_shelf_ids: Some(rpc::PowerShelfIdList {
                        ids: vec![power_shelf_id],
                    }),
                    pmc_macs: None,
                    components: vec![],
                },
            ),
        ),
        ..Default::default()
    })
}

async fn assert_rack_activity_version(
    fixture: &FirmwareObjectFixture,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = fixture.env.api.txn_begin().await?;
    let domain =
        component_manager::component_manager::lock_nvlink_domain(&mut txn, &fixture.domain_id)
            .await?;
    let activity = domain
        .config
        .maintenance_requested
        .clone()
        .unwrap()
        .activities
        .into_iter()
        .next()
        .unwrap();

    assert!(matches!(
        activity,
        MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some(version),
            ..
        } if version == FIRMWARE_OBJECT
    ));

    let mut config = (*domain.config).clone();
    config.maintenance_requested = None;
    db::nvlink_domain::lifecycle::update_config(&mut txn, &fixture.domain_id, &config).await?;
    txn.commit().await?;

    Ok(())
}

#[crate::sqlx_test]
async fn empty_version_resolves_profile_for_state_controller_paths(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = create_firmware_object_fixture(pool).await?;
    for request in [
        switch_request(fixture.switch_id, false),
        compute_request(fixture.machine_id, false),
        power_shelf_request(fixture.power_shelf_id, false),
    ] {
        crate::handlers::component_manager::update_component_firmware(&fixture.env.api, request)
            .await?;

        assert_rack_activity_version(&fixture).await?;
    }

    assert_eq!(
        fixture.fetcher.requested_urls.lock().unwrap().as_slice(),
        [FIRMWARE_OBJECT_URL; 3]
    );

    Ok(())
}

#[crate::sqlx_test]
async fn empty_version_resolves_profile_for_direct_rms_paths(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = create_firmware_object_fixture(pool).await?;
    for request in [
        switch_request(fixture.switch_id, true),
        compute_request(fixture.machine_id, true),
        power_shelf_request(fixture.power_shelf_id, true),
    ] {
        crate::handlers::component_manager::update_component_firmware(&fixture.env.api, request)
            .await?;
    }

    assert_eq!(
        fixture.compute_tray_manager.target_versions(),
        [FIRMWARE_OBJECT]
    );

    assert_eq!(
        fixture
            .nv_switch_manager
            .target_versions
            .lock()
            .unwrap()
            .as_slice(),
        [FIRMWARE_OBJECT]
    );

    assert_eq!(
        fixture
            .power_shelf_manager
            .target_versions
            .lock()
            .unwrap()
            .as_slice(),
        [FIRMWARE_OBJECT]
    );

    assert_eq!(
        fixture.fetcher.requested_urls.lock().unwrap().as_slice(),
        [FIRMWARE_OBJECT_URL; 3]
    );

    Ok(())
}

#[crate::sqlx_test]
async fn empty_version_skips_current_non_rms_switches(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (fixture, [_, switch_mac, _]) = create_pre_ingestion_firmware_fixture(pool.clone()).await?;

    let manager = &fixture.nv_switch_manager;
    *manager.non_rms.lock().unwrap() = true;

    let desired = crate::handlers::firmware::get_desired_firmware_versions(
        &fixture.env.api,
        Request::new(rpc::GetDesiredFirmwareVersionsRequest {}),
    )
    .await?
    .into_inner()
    .entries
    .into_iter()
    .find(|entry| !entry.component_versions.is_empty())
    .unwrap();

    let mut report = model::site_explorer::EndpointExplorationReport {
        versions: desired
            .component_versions
            .into_iter()
            .map(|(key, version)| Ok((serde_json::from_value(key.into())?, version)))
            .collect::<Result<_, serde_json::Error>>()?,
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;

    let address = db::machine_interface::lookup_bmc_ip_by_mac_address(&mut *txn, switch_mac)
        .await?
        .into_iter()
        .next()
        .unwrap();

    db::explored_endpoints::insert(address, &report, false, txn.as_mut()).await?;
    sqlx::query("UPDATE switches SET bmc_mac_address = $1 WHERE id = $2")
        .bind(switch_mac)
        .bind(fixture.switch_id)
        .execute(txn.as_mut())
        .await?;

    txn.commit().await?;

    let id_request = switch_request(fixture.switch_id, true).into_inner();

    let mac_request = rpc::UpdateComponentFirmwareRequest {
        bypass_state_controller: true,
        target: Some(rpc::update_component_firmware_request::Target::Switches(
            rpc::UpdateSwitchFirmwareTarget {
                switch_ids: None,
                bmc_macs: Some(rpc::MacAddressList {
                    mac_addresses: vec![switch_mac.to_string()],
                }),
                components: vec![],
            },
        )),
        ..Default::default()
    };

    for request in [id_request.clone(), mac_request] {
        let response = crate::handlers::component_manager::update_component_firmware(
            &fixture.env.api,
            Request::new(request),
        )
        .await?
        .into_inner();

        assert_eq!(response.results.len(), 1);

        assert_eq!(
            response.results[0].status,
            rpc::ComponentManagerStatusCode::Success as i32
        );
    }

    assert!(manager.target_versions.lock().unwrap().is_empty());
    assert!(fixture.fetcher.requested_urls.lock().unwrap().is_empty());

    *manager.non_rms.lock().unwrap() = false;
    *fixture.fetcher.response.lock().unwrap() = Err("firmware source unavailable".to_owned());

    let error = crate::handlers::component_manager::update_component_firmware(
        &fixture.env.api,
        Request::new(id_request.clone()),
    )
    .await
    .unwrap_err();

    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert!(manager.target_versions.lock().unwrap().is_empty());

    *manager.non_rms.lock().unwrap() = true;

    report
        .versions
        .values_mut()
        .for_each(|version| *version = "outdated".to_owned());

    sqlx::query("UPDATE explored_endpoints SET exploration_report = $1 WHERE address = $2")
        .bind(sqlx::types::Json(&report))
        .bind(address)
        .execute(&pool)
        .await?;

    crate::handlers::component_manager::update_component_firmware(
        &fixture.env.api,
        Request::new(id_request),
    )
    .await?;

    assert_eq!(manager.target_versions.lock().unwrap().as_slice(), [""]);

    Ok(())
}

async fn create_pre_ingestion_firmware_fixture(
    pool: sqlx::PgPool,
) -> Result<(FirmwareObjectFixture, [MacAddress; 3]), Box<dyn std::error::Error>> {
    let fixture = create_firmware_object_fixture(pool.clone()).await?;
    let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
    let compute_mac: MacAddress = "02:00:00:00:00:11".parse()?;
    let switch_mac: MacAddress = "02:00:00:00:00:12".parse()?;
    let shelf_mac: MacAddress = "02:00:00:00:00:13".parse()?;
    let nvos_mac: MacAddress = "02:00:00:00:00:14".parse()?;
    let mut txn = pool.txn_begin().await?;
    let underlay = db::network_segment::find_by_name(txn.as_mut(), "UNDERLAY").await?;

    db::expected_rack::create(
        txn.as_mut(),
        &ExpectedRack {
            rack_id: rack_id.clone(),
            rack_profile_id: RackProfileId::new("NVL72"),
            ..Default::default()
        },
    )
    .await?;

    for mac in [compute_mac, switch_mac, shelf_mac, nvos_mac] {
        db::machine_interface::create(
            txn.as_mut(),
            std::slice::from_ref(&underlay),
            &mac,
            false,
            AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;
    }

    db::expected_machine::create(
        txn.as_mut(),
        ExpectedMachine {
            id: None,
            bmc_mac_address: compute_mac,
            data: rpc::ExpectedMachine {
                chassis_serial_number: "pre-ingestion-compute".to_owned(),
                bmc_username: "factory-compute".into(),
                bmc_password: "factory-compute-pw".into(),
                rack_id: Some(rack_id.clone()),
                ..Default::default()
            }
            .try_into()?,
        },
    )
    .await?;

    db::expected_switch::create(
        &mut txn,
        ExpectedSwitch {
            bmc_mac_address: switch_mac,
            nvos_interfaces: vec![model::expected_switch::ExpectedNvosInterface {
                mac_address: nvos_mac,
                is_primary: true,
            }],
            serial_number: "pre-ingestion-switch".to_owned(),
            bmc_username: "factory-switch".into(),
            bmc_password: "factory-switch-pw".into(),
            nvos_username: Some("factory-nvos".into()),
            nvos_password: Some("factory-nvos-pw".into()),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;

    db::expected_power_shelf::create(
        txn.as_mut(),
        ExpectedPowerShelf {
            bmc_mac_address: shelf_mac,
            serial_number: "pre-ingestion-power-shelf".to_owned(),
            bmc_username: "factory-shelf".into(),
            bmc_password: "factory-shelf-pw".into(),
            rack_id: Some(rack_id),
            ..Default::default()
        },
    )
    .await?;

    txn.commit().await?;

    let bmc_keys = [compute_mac, switch_mac, shelf_mac].map(|mac| CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot {
            bmc_mac_address: mac,
        },
    });

    let nvos_key = CredentialKey::SwitchNvosAdmin {
        bmc_mac_address: switch_mac,
    };

    let credentials = Credentials::UsernamePassword {
        username: "test-user".to_owned(),
        password: "test-password".to_owned(),
    };

    for key in bmc_keys.into_iter().chain([nvos_key]) {
        fixture
            .env
            .api
            .credential_manager
            .set_credentials(&key, &credentials)
            .await
            .map_err(|error| error.to_string())?;
    }

    Ok((fixture, [compute_mac, switch_mac, shelf_mac]))
}

#[crate::sqlx_test]
async fn empty_version_resolves_profile_for_pre_ingestion_macs(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (
        FirmwareObjectFixture {
            env,
            compute_tray_manager,
            nv_switch_manager,
            power_shelf_manager,
            switch_id,
            power_shelf_id,
            machine_id,
            ..
        },
        [compute_mac, switch_mac, shelf_mac],
    ) = create_pre_ingestion_firmware_fixture(pool).await?;

    // Direct dispatch before ingestion must work with only expected inventory
    // credentials, and must pass those credentials through to each backend.
    for key in [compute_mac, switch_mac, shelf_mac]
        .map(|bmc_mac_address| CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        })
        .into_iter()
        .chain([CredentialKey::SwitchNvosAdmin {
            bmc_mac_address: switch_mac,
        }])
    {
        env.api
            .credential_manager
            .delete_credentials(&key)
            .await
            .map_err(|error| error.to_string())?;
    }

    for (mut request, mac) in [
        (compute_request(machine_id, false).into_inner(), compute_mac),
        (switch_request(switch_id, false).into_inner(), switch_mac),
        (
            power_shelf_request(power_shelf_id, false).into_inner(),
            shelf_mac,
        ),
    ] {
        let macs = Some(rpc::MacAddressList {
            mac_addresses: vec![mac.to_string()],
        });

        match request.target.as_mut().unwrap() {
            rpc::update_component_firmware_request::Target::ComputeTrays(target) => {
                target.machine_ids = None;
                target.bmc_macs = macs;
            }
            rpc::update_component_firmware_request::Target::Switches(target) => {
                target.switch_ids = None;
                target.bmc_macs = macs;
            }
            rpc::update_component_firmware_request::Target::PowerShelves(target) => {
                target.power_shelf_ids = None;
                target.pmc_macs = macs;
            }
            rpc::update_component_firmware_request::Target::Racks(_) => unreachable!(),
        }

        let response = crate::handlers::component_manager::update_component_firmware(
            &env.api,
            Request::new(request),
        )
        .await?
        .into_inner();

        assert_eq!(
            response.results,
            vec![rpc::ComponentResult {
                status: rpc::ComponentManagerStatusCode::Success as i32,
                mac_address: Some(mac.to_string()),
                ..Default::default()
            }]
        );
    }

    for versions in [
        compute_tray_manager.target_versions(),
        nv_switch_manager.target_versions.lock().unwrap().clone(),
        power_shelf_manager.target_versions.lock().unwrap().clone(),
    ] {
        assert_eq!(versions, [FIRMWARE_OBJECT]);
    }

    for (actual, users) in [
        (
            compute_tray_manager
                .submitted_credentials
                .lock()
                .unwrap()
                .clone(),
            vec!["compute"],
        ),
        (
            nv_switch_manager
                .submitted_credentials
                .lock()
                .unwrap()
                .clone(),
            vec!["switch", "nvos"],
        ),
        (
            power_shelf_manager
                .submitted_credentials
                .lock()
                .unwrap()
                .clone(),
            vec!["shelf"],
        ),
    ] {
        let expected = users
            .into_iter()
            .map(|user| Credentials::new(format!("factory-{user}"), format!("factory-{user}-pw")))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    Ok(())
}

#[crate::sqlx_test]
async fn empty_version_resolution_fails_before_direct_rms_dispatch(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = create_firmware_object_fixture(pool.clone()).await?;
    sqlx::query("UPDATE racks SET rack_profile_id = $1 WHERE id = $2")
        .bind(RackProfileId::new("NVL72_NO_SOURCE"))
        .bind(&fixture.rack_id)
        .execute(&pool)
        .await?;

    let error = crate::handlers::component_manager::update_component_firmware(
        &fixture.env.api,
        compute_request(fixture.machine_id, true),
    )
    .await
    .unwrap_err();

    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("has no firmware_object source"));

    sqlx::query("UPDATE racks SET rack_profile_id = $1 WHERE id = $2")
        .bind(RackProfileId::new("NVL72"))
        .bind(&fixture.rack_id)
        .execute(&pool)
        .await?;

    for (fetch_response, expected_code, expected_message) in [
        (
            Ok(String::new()),
            tonic::Code::FailedPrecondition,
            "firmware_object is unusable",
        ),
        (
            Ok("not-json".to_owned()),
            tonic::Code::FailedPrecondition,
            "firmware_object is unusable",
        ),
        (
            Err("firmware object fetch failed".to_owned()),
            tonic::Code::Unavailable,
            "firmware object fetch failed",
        ),
    ] {
        *fixture.fetcher.response.lock().unwrap() = fetch_response;

        let error = crate::handlers::component_manager::update_component_firmware(
            &fixture.env.api,
            compute_request(fixture.machine_id, true),
        )
        .await
        .unwrap_err();

        assert_eq!(error.code(), expected_code);
        assert!(error.message().contains(expected_message));
    }

    assert!(fixture.compute_tray_manager.target_versions().is_empty());

    Ok(())
}

fn request_credentials(switch: bool) -> rpc::ComponentCredentialOverrides {
    let pair = |name: &str| rpc::UsernamePassword {
        username: format!("request-{name}"),
        password: format!("request-{name}-password"),
    };
    rpc::ComponentCredentialOverrides {
        bmc: Some(pair("bmc")),
        nvos: switch.then(|| pair("nvos")),
    }
}

#[crate::sqlx_test]
async fn direct_dispatch_credential_overrides_reach_power_and_firmware_backends(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use rpc::component_power_control_request::Target as PowerTarget;
    use rpc::update_component_firmware_request::Target as FirmwareTarget;

    let (fixture, [compute_mac, switch_mac, shelf_mac]) =
        create_pre_ingestion_firmware_fixture(pool.clone()).await?;
    let mac_list = |mac: MacAddress| rpc::MacAddressList {
        mac_addresses: vec![mac.to_string()],
    };

    // Exercise each endpoint builder before and after ingestion. The fixture has
    // different factory and Vault credentials, so either unwanted lookup is visible.
    for ingested in [false, true] {
        if ingested {
            sqlx::query("UPDATE switches SET bmc_mac_address = $1 WHERE id = $2")
                .bind(switch_mac)
                .bind(fixture.switch_id)
                .execute(&pool)
                .await?;
            sqlx::query("UPDATE power_shelves SET bmc_mac_address = $1 WHERE id = $2")
                .bind(shelf_mac)
                .bind(fixture.power_shelf_id)
                .execute(&pool)
                .await?;
            sqlx::query("UPDATE machine_interfaces SET power_shelf_id = $1, interface_type = 'Bmc', association_type = 'PowerShelf' WHERE mac_address = $2")
                .bind(fixture.power_shelf_id).bind(shelf_mac).execute(&pool).await?;
        }
        for (mut firmware, mac, recorded, expected) in [
            (
                compute_request(fixture.machine_id, ingested).into_inner(),
                compute_mac,
                &fixture.compute_tray_manager.submitted_credentials,
                request_credentials(false),
            ),
            (
                switch_request(fixture.switch_id, ingested).into_inner(),
                switch_mac,
                &fixture.nv_switch_manager.submitted_credentials,
                request_credentials(true),
            ),
            (
                power_shelf_request(fixture.power_shelf_id, ingested).into_inner(),
                shelf_mac,
                &fixture.power_shelf_manager.submitted_credentials,
                request_credentials(false),
            ),
        ] {
            let power_target = match firmware.target.as_mut().unwrap() {
                FirmwareTarget::ComputeTrays(target) => {
                    if ingested {
                        PowerTarget::MachineIds(target.machine_ids.clone().unwrap())
                    } else {
                        target.machine_ids = None;
                        target.bmc_macs = Some(mac_list(mac));
                        PowerTarget::ComputeBmcMacs(mac_list(mac))
                    }
                }
                FirmwareTarget::Switches(target) => {
                    if ingested {
                        PowerTarget::SwitchIds(target.switch_ids.clone().unwrap())
                    } else {
                        target.switch_ids = None;
                        target.bmc_macs = Some(mac_list(mac));
                        PowerTarget::SwitchBmcMacs(mac_list(mac))
                    }
                }
                FirmwareTarget::PowerShelves(target) => {
                    if ingested {
                        PowerTarget::PowerShelfIds(target.power_shelf_ids.clone().unwrap())
                    } else {
                        target.power_shelf_ids = None;
                        target.pmc_macs = Some(mac_list(mac));
                        PowerTarget::PowerShelfPmcMacs(mac_list(mac))
                    }
                }
                FirmwareTarget::Racks(_) => unreachable!(),
            };
            firmware.credential_overrides = Some(request_credentials(true));
            use rpc::get_component_firmware_status_request::Target as StatusTarget;
            let status_target = match &power_target {
                PowerTarget::MachineIds(ids) => StatusTarget::MachineIds(ids.clone()),
                PowerTarget::SwitchIds(ids) => StatusTarget::SwitchIds(ids.clone()),
                PowerTarget::PowerShelfIds(ids) => StatusTarget::PowerShelfIds(ids.clone()),
                PowerTarget::ComputeBmcMacs(macs) => StatusTarget::ComputeBmcMacs(macs.clone()),
                PowerTarget::SwitchBmcMacs(macs) => StatusTarget::SwitchBmcMacs(macs.clone()),
                PowerTarget::PowerShelfPmcMacs(macs) => {
                    StatusTarget::PowerShelfPmcMacs(macs.clone())
                }
            };
            let power = rpc::ComponentPowerControlRequest {
                target: Some(power_target),
                action: ::rpc::common::SystemPowerControl::On as i32,
                bypass_state_controller: ingested,
                credential_overrides: firmware.credential_overrides.clone(),
            };
            let results = [
                crate::handlers::component_manager::component_power_control(
                    &fixture.env.api,
                    Request::new(power),
                )
                .await?
                .into_inner()
                .results,
                crate::handlers::component_manager::update_component_firmware(
                    &fixture.env.api,
                    Request::new(firmware),
                )
                .await?
                .into_inner()
                .results,
            ];
            for results in results {
                assert_eq!(results.len(), 1, "{mac}, ingested={ingested}");
                assert_eq!(
                    results[0].status,
                    rpc::ComponentManagerStatusCode::Success as i32,
                    "{results:?}"
                );
            }
            let statuses = crate::handlers::component_manager::get_component_firmware_status(
                &fixture.env.api,
                Request::new(rpc::GetComponentFirmwareStatusRequest {
                    target: Some(status_target),
                    credential_overrides: Some(request_credentials(true)),
                }),
            )
            .await?
            .into_inner()
            .statuses;
            assert!(!statuses.is_empty(), "{mac}, ingested={ingested}");
            assert!(
                statuses
                    .iter()
                    .all(|status| status
                        .result
                        .as_ref()
                        .is_some_and(|result| result.status
                            == rpc::ComponentManagerStatusCode::Success as i32)),
                "{statuses:?}"
            );
            let expected: Vec<_> = [expected.bmc, expected.nvos]
                .into_iter()
                .flatten()
                .map(|pair| Credentials::new(pair.username, pair.password))
                .collect();
            assert_eq!(
                *recorded.lock().unwrap(),
                [expected.clone(), expected.clone(), expected].concat(),
                "{mac}, ingested={ingested}"
            );
            recorded.lock().unwrap().clear();
        }
    }
    for mac in [compute_mac, switch_mac, shelf_mac] {
        let stored = fixture
            .env
            .api
            .credential_manager
            .get_credentials(&CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::BmcRoot {
                    bmc_mac_address: mac,
                },
            })
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(stored, Some(Credentials::new("test-user", "test-password")));
    }
    Ok(())
}

#[crate::sqlx_test]
async fn credential_overrides_only_apply_to_direct_targets_in_mixed_batches(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use rpc::component_power_control_request::Target as PowerTarget;
    use rpc::update_component_firmware_request::Target as FirmwareTarget;

    let (fixture, [compute_mac, switch_mac, shelf_mac]) =
        create_pre_ingestion_firmware_fixture(pool.clone()).await?;
    let machine = db::machine::find_one(&pool, &fixture.machine_id, Default::default())
        .await?
        .unwrap();
    let mixed_macs = |pre_ingestion: MacAddress, ingested: MacAddress| rpc::MacAddressList {
        mac_addresses: vec![pre_ingestion.to_string(), ingested.to_string()],
    };
    for (mut firmware, macs, is_switch, recorded) in [
        (
            compute_request(fixture.machine_id, false).into_inner(),
            mixed_macs(compute_mac, machine.status.bmc_info.mac.unwrap()),
            false,
            &fixture.compute_tray_manager.submitted_credentials,
        ),
        (
            switch_request(fixture.switch_id, false).into_inner(),
            mixed_macs(switch_mac, "02:00:00:00:00:01".parse()?),
            true,
            &fixture.nv_switch_manager.submitted_credentials,
        ),
        (
            power_shelf_request(fixture.power_shelf_id, false).into_inner(),
            mixed_macs(shelf_mac, "02:00:00:00:00:02".parse()?),
            false,
            &fixture.power_shelf_manager.submitted_credentials,
        ),
    ] {
        let overrides = request_credentials(is_switch);
        firmware.credential_overrides = Some(request_credentials(true));
        let power_target = match firmware.target.as_mut().unwrap() {
            FirmwareTarget::ComputeTrays(target) => {
                target.machine_ids = None;
                target.bmc_macs = Some(macs.clone());
                PowerTarget::ComputeBmcMacs(macs)
            }
            FirmwareTarget::Switches(target) => {
                target.switch_ids = None;
                target.bmc_macs = Some(macs.clone());
                PowerTarget::SwitchBmcMacs(macs)
            }
            FirmwareTarget::PowerShelves(target) => {
                target.power_shelf_ids = None;
                target.pmc_macs = Some(macs.clone());
                PowerTarget::PowerShelfPmcMacs(macs)
            }
            FirmwareTarget::Racks(_) => unreachable!(),
        };
        let power = rpc::ComponentPowerControlRequest {
            target: Some(power_target),
            action: ::rpc::common::SystemPowerControl::ForceOff as i32,
            credential_overrides: firmware.credential_overrides.clone(),
            ..Default::default()
        };
        let results = [
            crate::handlers::component_manager::component_power_control(
                &fixture.env.api,
                Request::new(power),
            )
            .await?
            .into_inner()
            .results,
            crate::handlers::component_manager::update_component_firmware(
                &fixture.env.api,
                Request::new(firmware),
            )
            .await?
            .into_inner()
            .results,
        ];
        for results in results {
            assert_eq!(results.len(), 2);
            assert!(
                results.iter().all(|result| {
                    result.status == rpc::ComponentManagerStatusCode::Success as i32
                }),
                "{results:?}"
            );
        }
        // Only the pre-ingestion target dispatches; the ingested target is queued.
        let expected: Vec<_> = [overrides.bmc, overrides.nvos]
            .into_iter()
            .flatten()
            .map(|pair| Credentials::new(pair.username, pair.password))
            .collect();
        assert_eq!(
            *recorded.lock().unwrap(),
            [expected.clone(), expected].concat()
        );
        assert_rack_activity_version(&fixture).await?;
    }

    let machine = db::machine::find_one(&pool, &fixture.machine_id, Default::default())
        .await?
        .unwrap();
    assert!(matches!(
        machine.machine_maintenance_requested.unwrap().operation,
        model::machine::MachineMaintenanceOperation::PowerOff { graceful: false }
    ));
    let switches = db::switch::find_by(
        &pool,
        db::ObjectColumnFilter::One(db::switch::IdColumn, &fixture.switch_id),
    )
    .await?;
    assert!(matches!(
        switches[0]
            .switch_maintenance_requested
            .as_ref()
            .unwrap()
            .operation,
        model::switch::SwitchMaintenanceOperation::PowerOff { graceful: false }
    ));
    let shelves = db::power_shelf::find_by(
        &pool,
        db::ObjectColumnFilter::One(db::power_shelf::IdColumn, &fixture.power_shelf_id),
    )
    .await?;
    assert!(matches!(
        shelves[0]
            .power_shelf_maintenance_requested
            .as_ref()
            .unwrap()
            .operation,
        model::power_shelf::PowerShelfMaintenanceOperation::PowerOff { graceful: false }
    ));
    Ok(())
}

#[crate::sqlx_test]
async fn credential_overrides_are_ignored_for_rack_updates_and_standalone_reprovisioning(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = create_firmware_object_fixture(pool.clone()).await?;
    let host = create_managed_host_with_hardware_info_template(
        &fixture.env,
        HardwareInfoTemplate::Default,
    )
    .await;
    let host_id: HostMachineId = host.id.into();
    for mut request in [
        compute_request(host_id, true).into_inner(),
        rpc::UpdateComponentFirmwareRequest {
            target_version: FIRMWARE_OBJECT.into(),
            target: Some(rpc::update_component_firmware_request::Target::Racks(
                rpc::UpdateFirmwareObjectTarget {
                    rack_ids: Some(rpc::RackIdList {
                        rack_ids: vec![fixture.rack_id.clone()],
                    }),
                },
            )),
            ..Default::default()
        },
    ] {
        request.credential_overrides = Some(request_credentials(true));
        let response = crate::handlers::component_manager::update_component_firmware(
            &fixture.env.api,
            Request::new(request),
        )
        .await?
        .into_inner();
        assert_eq!(response.results.len(), 1);
        assert_eq!(
            response.results[0].status,
            rpc::ComponentManagerStatusCode::Success as i32
        );
    }
    let after = db::machine::find_one(&pool, &host_id, Default::default())
        .await?
        .unwrap();
    assert_eq!(after.config.firmware_autoupdate, Some(true));
    assert_rack_activity_version(&fixture).await?;
    assert!(
        fixture
            .compute_tray_manager
            .submitted_credentials
            .lock()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn core_compute_firmware_status_rejects_device_overrides(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use rpc::get_component_firmware_status_request::Target;

    let fixture = create_firmware_object_fixture_with_compute_backend(pool, Backend::Core).await?;
    let ids = Target::MachineIds(::rpc::common::HostMachineIdList {
        machine_ids: vec![fixture.machine_id],
    });
    for (target, overrides) in [
        (ids.clone(), None),
        (ids, Some(request_credentials(false))),
        (
            Target::ComputeBmcMacs(rpc::MacAddressList {
                mac_addresses: vec!["02:00:00:00:00:03".to_owned()],
            }),
            Some(request_credentials(false)),
        ),
    ] {
        let expects_error = overrides.is_some();
        let result = crate::handlers::component_manager::get_component_firmware_status(
            &fixture.env.api,
            Request::new(rpc::GetComponentFirmwareStatusRequest {
                target: Some(target),
                credential_overrides: overrides,
            }),
        )
        .await;
        if expects_error {
            let error = result.unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert!(error.message().contains("core compute tray backend"));
        } else {
            assert_eq!(result?.into_inner().statuses.len(), 1);
        }
    }
    assert!(
        fixture
            .compute_tray_manager
            .submitted_credentials
            .lock()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

fn compute_status_request(
    fixture: &FirmwareObjectFixture,
    mac: Option<MacAddress>,
) -> rpc::GetComponentFirmwareStatusRequest {
    rpc::GetComponentFirmwareStatusRequest {
        target: Some(if let Some(mac) = mac {
            rpc::get_component_firmware_status_request::Target::ComputeBmcMacs(
                rpc::MacAddressList {
                    mac_addresses: vec![mac.to_string()],
                },
            )
        } else {
            rpc::get_component_firmware_status_request::Target::MachineIds(
                ::rpc::common::HostMachineIdList {
                    machine_ids: vec![fixture.machine_id],
                },
            )
        }),
        ..Default::default()
    }
}

#[crate::sqlx_test]
async fn compute_firmware_status_prefers_newer_rack_cycle(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::rack::{FirmwareProgressState, FirmwareUpgradeDeviceStatus, FirmwareUpgradeJob};
    let fixture = create_firmware_object_fixture(pool.clone()).await?;
    let machine = db::machine::find_one(&pool, &fixture.machine_id, Default::default())
        .await?
        .unwrap();
    let mac = machine.status.bmc_info.mac.unwrap();
    db::direct_dispatch_rms_job::save(
        &pool,
        mac,
        db::direct_dispatch_rms_job::RmsJobKind::FirmwareObject,
        "old-direct",
    )
    .await?;
    // Both predecessor signals would falsely report completion if selected.
    sqlx::query("UPDATE machines SET update_complete = true WHERE id = $1")
        .bind(fixture.machine_id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE direct_dispatch_rms_jobs SET created = now() - interval '1 day' WHERE bmc_mac = $1",
    )
    .bind(mac)
    .execute(&pool)
    .await?;
    let response = crate::handlers::component_manager::update_component_firmware(
        &fixture.env.api,
        compute_request(fixture.machine_id, false),
    )
    .await?
    .into_inner();
    assert_eq!(
        response.results[0].status,
        rpc::ComponentManagerStatusCode::Success as i32
    );
    let domain = db::nvlink_domain::lifecycle::find_snapshot(&pool, &fixture.domain_id)
        .await?
        .unwrap();
    let mut config = (*domain.config).clone();
    let accepted = config.maintenance_requested.clone().unwrap();
    let started = accepted.requested_at.unwrap() + chrono::Duration::seconds(1);
    // API wiring and retained status are proved here; controller production of
    // these existing job fields is covered by Domain controller tests.
    for (case, progress, cleanup, by_mac, credentials, expected) in [
        (
            "queued after admission",
            None,
            false,
            false,
            false,
            rpc::FirmwareUpdateState::FwStateQueued,
        ),
        (
            "running by MAC",
            Some(FirmwareProgressState::InProgress),
            false,
            true,
            false,
            rpc::FirmwareUpdateState::FwStateInProgress,
        ),
        (
            "completed after cleanup",
            Some(FirmwareProgressState::Completed),
            true,
            false,
            false,
            rpc::FirmwareUpdateState::FwStateCompleted,
        ),
        (
            "failed with overrides",
            Some(FirmwareProgressState::Failed),
            true,
            true,
            true,
            rpc::FirmwareUpdateState::FwStateFailed,
        ),
        (
            "unfinished child of failed parent",
            Some(FirmwareProgressState::InProgress),
            true,
            false,
            false,
            rpc::FirmwareUpdateState::FwStateFailed,
        ),
    ] {
        config.maintenance_requested = (!cleanup).then_some(accepted.clone());
        if progress.is_some() {
            // A saved direct reference between rack admission and recorded rack
            // start loses to that rack result before and after scope cleanup.
            sqlx::query("UPDATE direct_dispatch_rms_jobs SET job_id = 'intervening-direct', created = $2 WHERE bmc_mac = $1")
                .bind(mac).bind(started - chrono::Duration::milliseconds(500))
                .execute(&pool).await?;
        }
        let parent_failed = expected == rpc::FirmwareUpdateState::FwStateFailed
            && progress == Some(FirmwareProgressState::InProgress);
        let job = progress.map(|progress| FirmwareUpgradeJob {
            job_id: Some("rack-parent".into()),
            started_at: Some(started),
            status: Some(if parent_failed {
                FirmwareProgressState::Failed
            } else {
                progress.clone()
            }),
            machines: vec![FirmwareUpgradeDeviceStatus {
                node_id: fixture.machine_id.to_string(),
                mac: mac.to_string(),
                bmc_ip: String::new(),
                status: progress,
                job_id: Some("rack-child".into()),
                parent_job_id: Some("rack-parent".into()),
                error_message: Some("rack child failed".into()),
            }],
            ..Default::default()
        });
        let mut txn = pool.txn_begin().await?;
        db::nvlink_domain::lifecycle::update_config(&mut txn, &fixture.domain_id, &config).await?;
        let jobs = job
            .into_iter()
            .map(|job| (fixture.rack_id.clone(), job))
            .collect();
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            &mut txn,
            &fixture.domain_id,
            &jobs,
        )
        .await?;
        txn.commit().await?;
        // Device credentials must not restore the historical direct route.
        let mut request = compute_status_request(&fixture, by_mac.then_some(mac));
        if credentials {
            request.credential_overrides = Some(request_credentials(false));
        }
        let statuses = crate::handlers::component_manager::get_component_firmware_status(
            &fixture.env.api,
            Request::new(request),
        )
        .await?
        .into_inner()
        .statuses;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, expected as i32, "{case}");
        if expected == rpc::FirmwareUpdateState::FwStateFailed {
            assert!(
                statuses[0]
                    .result
                    .as_ref()
                    .unwrap()
                    .error
                    .contains(if parent_failed {
                        "maintenance failed"
                    } else {
                        "rack child failed"
                    })
            );
        }
    }
    assert!(
        fixture
            .compute_tray_manager
            .submitted_credentials
            .lock()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

// A retained job with no RMS handles models failure before dispatch.
async fn retained_compute_failure(
    pool: &sqlx::PgPool,
) -> Result<(FirmwareObjectFixture, MacAddress), Box<dyn std::error::Error>> {
    use model::rack::{FirmwareProgressState, FirmwareUpgradeDeviceStatus, FirmwareUpgradeJob};
    let fixture = create_firmware_object_fixture(pool.clone()).await?;
    let machine = db::machine::find_one(pool, &fixture.machine_id, Default::default())
        .await?
        .unwrap();
    let mac = machine.status.bmc_info.mac.unwrap();
    let job = FirmwareUpgradeJob {
        started_at: Some(chrono::Utc::now() - chrono::Duration::days(1)),
        status: Some(FirmwareProgressState::Failed),
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: fixture.machine_id.to_string(),
            mac: String::new(),
            bmc_ip: String::new(),
            status: FirmwareProgressState::Failed,
            job_id: None,
            parent_job_id: None,
            error_message: Some("failed before dispatch".into()),
        }],
        ..Default::default()
    };
    let mut txn = pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
        &mut txn,
        &fixture.domain_id,
        &[(fixture.rack_id.clone(), job)].into(),
    )
    .await?;
    txn.commit().await?;
    Ok((fixture, mac))
}

#[crate::sqlx_test]
async fn compute_status_preserves_legacy_host_without_direct_reference(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (fixture, _) = retained_compute_failure(&pool).await?;
    let mut txn = pool.txn_begin().await?;
    assert!(
        db::host_machine_update::try_trigger_host_reprovisioning_request(
            txn.as_mut(),
            "Automated",
            &fixture.machine_id
        )
        .await?
    );
    db::machine::update_state(
        txn.as_mut(),
        &fixture.machine_id,
        &model::machine::ManagedHostState::HostReprovision {
            reprovision_state: model::machine::HostReprovisionState::CheckingFirmware,
            retry_count: 0,
        },
    )
    .await?;
    txn.commit().await?;
    let statuses = crate::handlers::component_manager::get_component_firmware_status(
        &fixture.env.api,
        Request::new(compute_status_request(&fixture, None)),
    )
    .await?
    .into_inner()
    .statuses;
    assert_eq!(
        statuses[0].state,
        rpc::FirmwareUpdateState::FwStateVerifying as i32
    );
    Ok(())
}

#[crate::sqlx_test]
async fn compute_status_only_polls_direct_after_retained_failure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (fixture, mac) = retained_compute_failure(&pool).await?;
    db::direct_dispatch_rms_job::save(
        &pool,
        mac,
        db::direct_dispatch_rms_job::RmsJobKind::FirmwareObject,
        "old-direct",
    )
    .await?;
    sqlx::query("UPDATE direct_dispatch_rms_jobs SET created = now() - interval '2 days' WHERE bmc_mac = $1")
        .bind(mac).execute(&pool).await?;
    let statuses = crate::handlers::component_manager::get_component_firmware_status(
        &fixture.env.api,
        Request::new(compute_status_request(&fixture, None)),
    )
    .await?
    .into_inner()
    .statuses;
    assert_eq!(
        statuses[0].state,
        rpc::FirmwareUpdateState::FwStateFailed as i32
    );
    assert!(statuses[0].target_version.is_empty());
    assert!(
        fixture
            .compute_tray_manager
            .submitted_credentials
            .lock()
            .unwrap()
            .is_empty()
    );
    db::direct_dispatch_rms_job::save(
        &pool,
        mac,
        db::direct_dispatch_rms_job::RmsJobKind::FirmwareObject,
        "new-direct",
    )
    .await?;
    crate::handlers::component_manager::get_component_firmware_status(
        &fixture.env.api,
        Request::new(compute_status_request(&fixture, None)),
    )
    .await?;
    assert!(
        !fixture
            .compute_tray_manager
            .submitted_credentials
            .lock()
            .unwrap()
            .is_empty()
    );
    Ok(())
}
