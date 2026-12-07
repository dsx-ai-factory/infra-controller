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

use ::rpc::machine_discovery::Gpu;
use carbide_instrument::testing::MetricsCapture;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialWriter, Credentials,
};
use carbide_uuid::nvlink::{NvLinkDomainId, NvLinkPartitionId};
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use common::api_fixtures::instance::{
    create_instance_with_nvlink_config, update_instance_nvlink_config,
};
use common::api_fixtures::network_segment::{
    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2, create_network_segment,
};
use common::api_fixtures::nvl_logical_partition::create_nvl_logical_partition;
use common::api_fixtures::site_explorer::{
    TestRackDbBuilder, new_host, register_expected_switch_exploration_results,
};
use common::api_fixtures::{
    TestEnv, TestManagedHost, create_managed_host_with_hardware_info_template,
    insert_nvlink_nmxc_endpoint_from_managed_host,
};
use db::{ObjectColumnFilter, TransactionVending as _, rack as db_rack, switch as db_switch};
use ipnetwork::IpNetwork;
use libnmxc::nmxc_model::{GetGpuInfoListRequest, GetPartitionInfoListRequest, GpuAttr};
use model::expected_switch::ExpectedSwitch;
use model::instance::config::nvlink::InstanceNvLinkConfig;
use model::metadata::Metadata;
use model::power_shelf::{NewPowerShelf, PowerShelfConfig};
use model::rack::{MaintenanceActivity, RackState};
use model::switch::{
    CONTROL_PLANE_STATE_CONFIGURED, FabricManagerState, FabricManagerStatus, NewSwitch,
    SwitchConfig, SwitchControllerState,
};
use model::test_support::{HardwareInfoTemplate, ManagedHostConfig};
use rpc::forge::TenantState;
use rpc::forge::forge_server::Forge;

use crate::test_support::fixture_config::{FixtureDefault, ManagedHostConfigExt};
use crate::test_support::mac_address_pool::{
    EXPECTED_SWITCH_BMC_MAC_ADDRESS_POOL, EXPECTED_SWITCH_NVOS_MAC_ADDRESS_POOL,
};
use crate::test_support::network::TEST_SITE_PREFIXES;
use crate::tests::common;
use crate::tests::common::api_fixtures::TestEnvOverrides;
use crate::tests::common::api_fixtures::nvl_logical_partition::NvlLogicalPartitionFixture;

const SWITCH_BMC_STATIC_IP: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 1, 50));
const SWITCH_NVOS_STATIC_IP: std::net::IpAddr =
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1));
const NMXC_SIMULATOR_PORT: u16 = 9601;
const NVLINK_GROUPS_METRIC: &str = "carbide_nvlink_partition_monitor_groups_total";

#[crate::sqlx_test]
async fn test_nmx_c_partition_id_migration_deletes_legacy_nmx_m_rows(pool: sqlx::PgPool) {
    let mut conn = pool.acquire().await.unwrap();

    sqlx::query("ALTER TABLE nvlink_partitions RENAME COLUMN nmx_c_partition_id TO nmx_m_id")
        .execute(conn.as_mut())
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE nvlink_partitions ALTER COLUMN nmx_m_id TYPE VARCHAR USING nmx_m_id::VARCHAR",
    )
    .execute(conn.as_mut())
    .await
    .unwrap();
    sqlx::query(
        "ALTER TABLE nvlink_partitions ADD CONSTRAINT nvlink_partitions_nmx_m_id_key UNIQUE (nmx_m_id)",
    )
    .execute(conn.as_mut())
    .await
    .unwrap();

    sqlx::query(
        "WITH lp AS (
            INSERT INTO nvlink_logical_partitions (tenant_organization_id, config_version)
            VALUES ('tenant', 'V1-T1666644937952267')
            RETURNING id
        )
        INSERT INTO nvlink_partitions (nmx_m_id, name, domain_uuid, logical_partition_id)
        SELECT '699c4bdb83acac93e9c1476f', 'legacy_partition', gen_random_uuid(), id
        FROM lp",
    )
    .execute(conn.as_mut())
    .await
    .unwrap();

    let row_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nvlink_partitions")
        .fetch_one(conn.as_mut())
        .await
        .unwrap();
    assert_eq!(row_count, 1);

    sqlx::raw_sql(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../api-db/migrations.pre-squash.20260708172302/20260526120000_nvlink_partitions_nmx_c_partition_id.sql"
    )))
    .execute(conn.as_mut())
    .await
    .unwrap();

    let row_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nvlink_partitions")
        .fetch_one(conn.as_mut())
        .await
        .unwrap();
    assert_eq!(row_count, 0);

    let legacy_column_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM information_schema.columns
         WHERE table_name = 'nvlink_partitions'
             AND column_name = 'nmx_m_id'",
    )
    .fetch_one(conn.as_mut())
    .await
    .unwrap();
    assert_eq!(legacy_column_count, 0);

    let nmx_c_column_type: String = sqlx::query_scalar(
        "SELECT data_type
         FROM information_schema.columns
         WHERE table_name = 'nvlink_partitions'
             AND column_name = 'nmx_c_partition_id'",
    )
    .fetch_one(conn.as_mut())
    .await
    .unwrap();
    assert_eq!(nmx_c_column_type, "integer");
}

#[crate::sqlx_test]
async fn test_create_instance_with_nvl_config(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let mut nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    nvl_config.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = None;
    });
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);

    // delete logical partition. As no physical partitions are present, we expect logical partition to be
    // fully deleted after we run one iteration of monitor
    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id),
            },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::forge::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: logical_ids_list.partition_ids,
        include_history: false,
    });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partitions.len(), 1);

    let clone3 = logical_partition_list.partitions[0].clone();
    assert_eq!(logical_partition_id, clone3.id.unwrap());
    assert_eq!(
        _logical_partition.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Terminating
    );

    env.run_nvl_partition_monitor_iteration().await;
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 0);
}

/// A test env with the partition monitor enabled and, when given, a
/// `partition_monitor_full_check_interval` other than the default.
async fn create_partition_monitor_test_env(
    pool: sqlx::PgPool,
    full_check_interval: Option<std::time::Duration>,
) -> TestEnv {
    let mut config = common::api_fixtures::get_config();
    let nvlink_config = config
        .nvlink_config
        .as_mut()
        .expect("test config has nvlink_config");
    nvlink_config.enabled = true;
    if let Some(interval) = full_check_interval {
        nvlink_config.partition_monitor_full_check_interval = interval;
    }
    common::api_fixtures::create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config),
    )
    .await
}

/// Creates a host whose GPUs all join one logical partition. The instance
/// builder runs the monitor until the group has nothing left to apply.
async fn create_partitioned_host(env: &TestEnv) -> TestManagedHost {
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _,
    } = create_nvl_logical_partition(env, "test_partition".to_string()).await;
    let mh = create_managed_host_with_hardware_info_template(
        env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;
    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: machine
            .status
            .as_ref()
            .unwrap()
            .discovery_info
            .as_ref()
            .unwrap()
            .gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };
    let (_tinstance, instance) =
        create_instance_with_nvlink_config(env, &mh, nvl_config, segment_id).await;
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    mh
}

/// `observed_at` of the host's stored NVLink observation. A checked group
/// rewrites it on every pass; a skipped group leaves it alone.
async fn nvlink_observed_at(
    mh: &TestManagedHost,
    pool: &sqlx::PgPool,
) -> chrono::DateTime<chrono::Utc> {
    mh.host()
        .db_machine(pool)
        .await
        .status
        .nvlink_status_observation
        .expect("expected nvlink_status_observation to be set")
        .observed_at
}

/// Adds a switch to `rack_id` that is not an NMX-C endpoint.
async fn add_rack_switch(pool: &sqlx::PgPool, rack_id: &RackId, serial: &str) -> SwitchId {
    let switch_id = model::switch::switch_id::from_hardware_info(
        serial,
        "NVIDIA",
        "Switch",
        carbide_uuid::switch::SwitchIdSource::ProductBoardChassisSerial,
        carbide_uuid::switch::SwitchType::NvLink,
    )
    .expect("switch id");
    let mut txn = pool.txn_begin().await.expect("begin txn");
    db_switch::create(
        txn.as_mut(),
        &NewSwitch {
            id: switch_id,
            config: SwitchConfig {
                name: serial.to_string(),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: None,
            metadata: None,
            rack_id: Some(rack_id.clone()),
            slot_number: Some(1),
            tray_index: Some(0),
        },
    )
    .await
    .expect("create switch");
    txn.commit().await.expect("commit switch");
    switch_id
}

async fn add_rack_power_shelf(pool: &sqlx::PgPool, rack_id: &RackId) -> PowerShelfId {
    let shelf_id = PowerShelfId::from(uuid::Uuid::new_v4());
    let mut txn = pool.txn_begin().await.expect("begin txn");
    db::power_shelf::create(
        txn.as_mut(),
        &NewPowerShelf {
            id: shelf_id,
            config: PowerShelfConfig {
                name: "Shelf1".to_string(),
                capacity: None,
                voltage: None,
            },
            bmc_mac_address: None,
            metadata: None,
            rack_id: Some(rack_id.clone()),
        },
    )
    .await
    .expect("create power shelf");
    txn.commit().await.expect("commit power shelf");
    shelf_id
}

async fn switch_nvlink_domain_uuid(
    pool: &sqlx::PgPool,
    switch_id: &SwitchId,
) -> Option<NvLinkDomainId> {
    let switch = db_switch::find_by_id(pool, switch_id)
        .await
        .expect("load switch")
        .expect("switch");
    switch.nvlink_domain_uuid
}

async fn power_shelf_nvlink_domain_uuid(
    pool: &sqlx::PgPool,
    shelf_id: &PowerShelfId,
) -> Option<NvLinkDomainId> {
    let shelf = db::power_shelf::find_by_id(pool, shelf_id)
        .await
        .expect("load power shelf")
        .expect("power shelf");
    shelf.nvlink_domain_uuid
}

/// A converged group is skipped until its full check is due: NMX-C is not
/// contacted and the stored observation is left alone. The inputs compared
/// are the database's, so a partition removed on the NMX-C side alone does
/// not trigger a check either.
#[crate::sqlx_test]
async fn test_partition_monitor_skips_converged_group_until_full_check(pool: sqlx::PgPool) {
    let env = create_partition_monitor_test_env(pool.clone(), None).await;
    let mh = create_partitioned_host(&env).await;
    let observed_at = nvlink_observed_at(&mh, &pool).await;
    let partition_list_calls = env.nmxc_sim_client.partition_info_list_calls();

    let metrics = MetricsCapture::for_registry(env.test_meter.registry());
    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        metrics.counter_delta(NVLINK_GROUPS_METRIC, &[("outcome", "skipped_unchanged")]) >= 1.0
    );
    drop(metrics);
    assert_eq!(nvlink_observed_at(&mh, &pool).await, observed_at);
    assert_eq!(
        env.nmxc_sim_client.partition_info_list_calls(),
        partition_list_calls
    );

    // Remove the tenant partition on the NMX-C side only.
    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(nmxc_partitions.len(), 1);
    let partition_id = nmxc_partitions[0]
        .partition_id
        .as_ref()
        .expect("simulator partition has an id")
        .partition_id;
    nmxc_sim_client
        .delete_partition(libnmxc::nmxc_model::DeletePartitionRequest {
            context: None,
            partition_id: Some(libnmxc::nmxc_model::PartitionId { partition_id }),
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
            name: String::new(),
        })
        .await
        .unwrap();
    let partition_list_calls = env.nmxc_sim_client.partition_info_list_calls();

    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(nvlink_observed_at(&mh, &pool).await, observed_at);
    assert_eq!(
        env.nmxc_sim_client.partition_info_list_calls(),
        partition_list_calls
    );
}

/// A skipped rack republishes the domain UUID of its last full check to a
/// switch or power shelf added to the rack since then, so neither waits for
/// the next full check to receive it.
#[crate::sqlx_test]
async fn test_partition_monitor_skipped_rack_republishes_domain_uuid(pool: sqlx::PgPool) {
    let env = create_partition_monitor_test_env(pool.clone(), None).await;
    let mh = create_partitioned_host(&env).await;

    // Move the converged host into a rack whose primary switch is the NMX-C endpoint.
    let rack_id: RackId = "rack_1".parse().expect("rack id");
    let mut txn = pool.txn_begin().await.expect("begin txn");
    TestRackDbBuilder::new()
        .with_rack_id(rack_id.clone())
        .persist(&mut txn)
        .await
        .expect("create rack");
    sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
        .bind(rack_id.as_str())
        .bind(mh.id)
        .execute(txn.as_mut())
        .await
        .expect("set machine rack_id");
    txn.commit().await.expect("commit rack");
    let endpoint_switch_id = create_rack_switch_for_nmxc_simulator(&env, &rack_id).await;

    // The rack group's first pass is a full check and publishes its domain.
    env.run_nvl_partition_monitor_iteration().await;
    let domain_uuid = switch_nvlink_domain_uuid(&pool, &endpoint_switch_id)
        .await
        .expect("endpoint switch has the rack's domain UUID");

    let added_switch_id = add_rack_switch(&pool, &rack_id, "SW-SN-002").await;
    let added_shelf_id = add_rack_power_shelf(&pool, &rack_id).await;
    let partition_list_calls = env.nmxc_sim_client.partition_info_list_calls();

    let metrics = MetricsCapture::for_registry(env.test_meter.registry());
    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        metrics.counter_delta(NVLINK_GROUPS_METRIC, &[("outcome", "skipped_unchanged")]) >= 1.0
    );
    drop(metrics);
    assert_eq!(
        env.nmxc_sim_client.partition_info_list_calls(),
        partition_list_calls
    );
    assert_eq!(
        switch_nvlink_domain_uuid(&pool, &added_switch_id).await,
        Some(domain_uuid)
    );
    assert_eq!(
        power_shelf_nvlink_domain_uuid(&pool, &added_shelf_id).await,
        Some(domain_uuid)
    );
}

/// The partition monitor's merge report on a rack, if it carries one.
async fn rack_partition_monitor_report(
    pool: &sqlx::PgPool,
    rack_id: &RackId,
) -> Option<health_report::HealthReport> {
    let reports: Option<sqlx::types::Json<model::health::HealthReportSources>> =
        sqlx::query_scalar("SELECT health_reports FROM racks WHERE id = $1")
            .bind(rack_id.as_str())
            .fetch_one(pool)
            .await
            .expect("load rack health reports");
    reports.and_then(|json| json.0.merges.get("nvlink-partition-monitor").cloned())
}

/// A rack whose NMX-C stays unusable gets a `NmxcUnreachable` alert from the
/// monitor only after `partition_monitor_unreachable_alert_after` consecutive
/// failed passes, the stored alert is not rewritten while the outage lasts,
/// and the first pass that reaches NMX-C again clears it.
#[crate::sqlx_test]
async fn test_partition_monitor_debounces_rack_nmxc_unreachable_alert(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    let nvlink_config = config
        .nvlink_config
        .as_mut()
        .expect("test config has nvlink_config");
    nvlink_config.enabled = true;
    nvlink_config.partition_monitor_unreachable_alert_after =
        std::num::NonZeroU32::new(2).expect("non-zero");
    // Every pass must contact NMX-C: a rack skipped by change detection is
    // not checked, so its outage would surface only at its next full check.
    nvlink_config.partition_monitor_full_check_interval = std::time::Duration::ZERO;
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;
    let mh = create_partitioned_host(&env).await;

    let rack_id: RackId = "rack_1".parse().expect("rack id");
    let mut txn = pool.txn_begin().await.expect("begin txn");
    TestRackDbBuilder::new()
        .with_rack_id(rack_id.clone())
        .persist(&mut txn)
        .await
        .expect("create rack");
    sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
        .bind(rack_id.as_str())
        .bind(mh.id)
        .execute(txn.as_mut())
        .await
        .expect("set machine rack_id");
    txn.commit().await.expect("commit rack");
    create_rack_switch_for_nmxc_simulator(&env, &rack_id).await;

    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        rack_partition_monitor_report(&pool, &rack_id)
            .await
            .is_none(),
        "a reachable rack carries no report"
    );

    env.nmxc_sim_client.set_hello_fails(true);
    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        rack_partition_monitor_report(&pool, &rack_id)
            .await
            .is_none(),
        "one failed pass is below the threshold"
    );

    env.run_nvl_partition_monitor_iteration().await;
    let report = rack_partition_monitor_report(&pool, &rack_id)
        .await
        .expect("second consecutive failure raises the alert");
    let [alert] = report.alerts.as_slice() else {
        panic!("expected one alert, got {:?}", report.alerts);
    };
    assert_eq!(alert.id, health_report::HealthProbeId::nmxc_unreachable());
    assert!(
        alert
            .target
            .as_deref()
            .is_some_and(|t| t.starts_with("http")),
        "target is the rack's NMX-C endpoint URL, got {:?}",
        alert.target
    );
    assert_eq!(
        alert.classifications,
        vec![health_report::HealthAlertClassification::hardware()]
    );

    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(
        rack_partition_monitor_report(&pool, &rack_id).await,
        Some(report),
        "a stored alert is not rewritten while the outage continues"
    );

    env.nmxc_sim_client.set_hello_fails(false);
    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        rack_partition_monitor_report(&pool, &rack_id)
            .await
            .is_none(),
        "the first reachable pass clears the alert"
    );
}

/// `partition_monitor_full_check_interval = "0s"` turns change detection
/// off, so a converged group is reconciled on every pass.
#[crate::sqlx_test]
async fn test_partition_monitor_zero_full_check_interval_reconciles_every_pass(pool: sqlx::PgPool) {
    let env =
        create_partition_monitor_test_env(pool.clone(), Some(std::time::Duration::ZERO)).await;
    let mh = create_partitioned_host(&env).await;
    let observed_at = nvlink_observed_at(&mh, &pool).await;
    let partition_list_calls = env.nmxc_sim_client.partition_info_list_calls();

    let metrics = MetricsCapture::for_registry(env.test_meter.registry());
    env.run_nvl_partition_monitor_iteration().await;
    assert!(metrics.counter_delta(NVLINK_GROUPS_METRIC, &[("outcome", "reconciled")]) >= 1.0);
    drop(metrics);
    assert!(nvlink_observed_at(&mh, &pool).await > observed_at);
    assert_eq!(
        env.nmxc_sim_client.partition_info_list_calls(),
        partition_list_calls + 1
    );
}

#[crate::sqlx_test]
async fn test_detach_gpus_from_partition_by_clearing_nvlink_config(pool: sqlx::PgPool) {
    // In our tests so far, we detach a GPU from a partition by setting the logical partition ID in the
    // config to None. For tenants using the API, when they detach they omit the GPU they want to detach from the
    // gpu_configs array (so for detaching an entire instance we would get an empty array).

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let mut nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    // Check that NMX-C reflects the partition (in-memory / test sim client).
    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(nmxc_partitions.len(), 1);

    nvl_config.gpu_configs = vec![];
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);

    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    // The tenant partition is gone and the released GPUs are parked in the
    // tray default partition rather than left outside every partition.
    assert_eq!(nmxc_partitions.len(), 1);
    assert_eq!(nmxc_partitions[0].name, "tray_partition_0");
    assert_eq!(nmxc_partitions[0].gpu_uid_list.len(), gpus.len());

    // delete logical partition. As no physical partitions are present, we expect logical partition to be
    // fully deleted after we run one iteration of monitor
    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id),
            },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::forge::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: logical_ids_list.partition_ids,
        include_history: false,
    });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partitions.len(), 1);

    let clone3 = logical_partition_list.partitions[0].clone();
    assert_eq!(logical_partition_id, clone3.id.unwrap());
    assert_eq!(
        _logical_partition.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Terminating
    );

    env.run_nvl_partition_monitor_iteration().await;
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 0);
}

#[crate::sqlx_test]
async fn test_with_multiple_nv_link_logical_partitions(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    // create two nvlink logical partitions
    let NvlLogicalPartitionFixture {
        id: logical_partition_id1,
        logical_partition: _logical_partition1,
    } = create_nvl_logical_partition(&env, "test_partition1".to_string()).await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id2,
        logical_partition: _logical_partition2,
    } = create_nvl_logical_partition(&env, "test_partition2".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 2);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    let nvl_logical_partition_id = if platform_info.module_id - 1 > 2 {
                        Some(logical_partition_id2)
                    } else {
                        Some(logical_partition_id1)
                    };
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: nvl_logical_partition_id,
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    env.run_nvl_partition_monitor_iteration().await;

    // get all nvlink physical partition ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    // if partition_monitor did its job, we expect two nvlink partitions to be created
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 2);
}

#[crate::sqlx_test]
async fn test_nvl_partition_monitor_adds_successful_partitions_when_some_creates_fail(
    pool: sqlx::PgPool,
) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    // Allow two creates: the first parks the instance's initially unpartitioned
    // GPUs in the tray default partition, the second is the first tenant
    // partition. The second tenant partition create then fails.
    let mut overrides = TestEnvOverrides::with_config(config);
    overrides.nmxc_fail_after_n_creates = Some(2);

    let env = common::api_fixtures::create_test_env_with_overrides(pool.clone(), overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id1,
        logical_partition: _logical_partition1,
    } = create_nvl_logical_partition(&env, "test_partition1".to_string()).await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id2,
        logical_partition: _logical_partition2,
    } = create_nvl_logical_partition(&env, "test_partition2".to_string()).await;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;

    let discovery_info = mh
        .host()
        .rpc_machine()
        .await
        .status
        .unwrap()
        .discovery_info
        .unwrap();
    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: None,
                    }
                })
            })
            .collect(),
    };

    let (_tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    let nvl_logical_partition_id = if platform_info.module_id - 1 > 2 {
                        Some(logical_partition_id2)
                    } else {
                        Some(logical_partition_id1)
                    };
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: nvl_logical_partition_id,
                    }
                })
            })
            .collect(),
    };
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    // The monitor should successfully create one partition, but the second creation should fail.
    let metrics = MetricsCapture::for_registry(env.test_meter.registry());
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;
    assert!(
        metrics.counter_delta(NVLINK_GROUPS_METRIC, &[("outcome", "operations_failed")]) >= 1.0,
        "a group whose create failed must count as operations_failed"
    );
    drop(metrics);

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();

    assert_eq!(
        ids_all.partition_ids.len(),
        1,
        "expected exactly one partition in DB when one NMX-C create fails"
    );
}

/// A logical partition that scales its multicast groups limit with GPU count gets a
/// physical partition sized for its assigned GPUs, and is not created at all while the
/// domain cannot grant that limit. One that does not opt in keeps the flat default and
/// its fallback to 0. Both rows record the limit the partition was created with.
#[crate::sqlx_test]
async fn test_partition_monitor_scales_multicast_limit_for_opted_in_logical_partition(
    pool: sqlx::PgPool,
) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let scaled_id = env
        .api
        .create_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionCreationRequest {
                id: None,
                config: Some(rpc::forge::NvLinkLogicalPartitionConfig {
                    metadata: Some(rpc::forge::Metadata {
                        name: "scaled".to_string(),
                        ..Default::default()
                    }),
                    tenant_organization_id: "example".to_string(),
                    scale_multicast_with_gpu_count: Some(true),
                }),
            },
        ))
        .await
        .expect("create scaled logical partition")
        .into_inner()
        .id
        .expect("logical partition id");
    let flat_id = create_nvl_logical_partition(&env, "flat".to_string())
        .await
        .id;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let gpus: Vec<Gpu> = mh
        .host()
        .rpc_machine()
        .await
        .status
        .unwrap()
        .discovery_info
        .unwrap()
        .gpus
        .to_vec();
    let nvl_config =
        |logical_partition_of: &dyn Fn(u32) -> Option<_>| rpc::forge::InstanceNvLinkConfig {
            gpu_configs: gpus
                .iter()
                .filter_map(|gpu| gpu.platform_info.as_ref())
                .map(|platform_info| rpc::forge::InstanceNvLinkGpuConfig {
                    device_instance: platform_info.module_id - 1,
                    logical_partition_id: logical_partition_of(platform_info.module_id - 1),
                })
                .collect(),
        };

    let (_tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config(&|_| None), segment_id).await;

    // Two GPUs for each logical partition, in a domain that can grant neither the scaled
    // limit for two GPUs (28) nor the flat default (56).
    env.nmxc_sim_client.set_multicast_groups_budget(Some(20));
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config(&|device_instance| {
            Some(if device_instance < 2 {
                scaled_id
            } else {
                flat_id
            })
        }))
        .unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    let recorded_limit = |logical_partition_id| {
        let pool = pool.clone();
        async move {
            nvl_physical_partition_rows(&pool)
                .await
                .into_iter()
                .find(|row| row.logical_partition_id == Some(logical_partition_id))
                .map(|row| row.multicast_groups_limit)
        }
    };

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(
        recorded_limit(flat_id).await,
        Some(Some(0)),
        "a flat partition falls back to no multicast groups and records it"
    );
    assert_eq!(
        recorded_limit(scaled_id).await,
        None,
        "a scaled partition is not created while its limit cannot be granted"
    );

    // Once the domain has room, the pending create is retried at the scaled limit.
    env.nmxc_sim_client.set_multicast_groups_budget(None);
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(
        recorded_limit(scaled_id).await,
        Some(Some(28)),
        "floor(3.55 * 2 GPUs) * 4"
    );
}

/// An opted-in partition whose GPU count changes is deleted and created again at the
/// limit for its new count. A grow waits while the domain lacks the free multicast
/// groups it needs, with the partition kept as it is; a shrink applies straight away.
#[crate::sqlx_test]
async fn test_partition_monitor_recreates_scaled_partition_when_its_gpu_count_changes(
    pool: sqlx::PgPool,
) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let scaled_id = env
        .api
        .create_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionCreationRequest {
                id: None,
                config: Some(rpc::forge::NvLinkLogicalPartitionConfig {
                    metadata: Some(rpc::forge::Metadata {
                        name: "scaled".to_string(),
                        ..Default::default()
                    }),
                    tenant_organization_id: "example".to_string(),
                    scale_multicast_with_gpu_count: Some(true),
                }),
            },
        ))
        .await
        .expect("create scaled logical partition")
        .into_inner()
        .id
        .expect("logical partition id");

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let gpus: Vec<Gpu> = mh
        .host()
        .rpc_machine()
        .await
        .status
        .unwrap()
        .discovery_info
        .unwrap()
        .gpus
        .to_vec();
    let assign_first = |count: u32| rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| gpu.platform_info.as_ref())
            .map(|platform_info| rpc::forge::InstanceNvLinkGpuConfig {
                device_instance: platform_info.module_id - 1,
                logical_partition_id: (platform_info.module_id - 1 < count).then_some(scaled_id),
            })
            .collect(),
    };

    let (_tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, assign_first(0), segment_id).await;
    let assign = |count: u32| {
        let pool = pool.clone();
        let instance_id = instance.id();
        let config = InstanceNvLinkConfig::try_from(assign_first(count)).unwrap();
        async move {
            let mut txn = pool.txn_begin().await.unwrap();
            update_instance_nvlink_config(&mut txn, &instance_id, &config).await;
            txn.commit().await.unwrap();
        }
    };
    // The scaled partition's row and the GPUs NMX-C lists in it.
    let scaled_partition = || {
        let pool = pool.clone();
        let sim = env.nmxc_sim_client.clone();
        async move {
            let rows: Vec<_> = nvl_physical_partition_rows(&pool)
                .await
                .into_iter()
                .filter(|row| row.logical_partition_id == Some(scaled_id))
                .collect();
            assert_eq!(
                rows.len(),
                1,
                "one physical partition for the logical partition"
            );
            let gpus = sim
                .partitions()
                .into_iter()
                .find(|(name, _)| name.starts_with(&scaled_id.to_string()))
                .map(|(_, gpus)| gpus.len())
                .unwrap_or_default();
            (rows[0].id, rows[0].multicast_groups_limit, gpus)
        }
    };
    let run_passes = |passes: usize| {
        let env = &env;
        async move {
            for _ in 0..passes {
                env.run_nvl_partition_monitor_iteration().await;
            }
        }
    };

    assign(2).await;
    run_passes(2).await;
    let (first_row, first_limit, first_gpus) = scaled_partition().await;
    assert_eq!(
        (first_limit, first_gpus),
        (Some(28), 2),
        "created for two GPUs"
    );

    // Two more GPUs, in a domain that can grant no more groups: they join the partition,
    // which keeps its limit until the domain has room.
    env.nmxc_sim_client.set_multicast_groups_budget(Some(28));
    assign(4).await;
    run_passes(3).await;
    let (row, limit, gpus) = scaled_partition().await;
    assert_eq!(
        (row, limit, gpus),
        (first_row, Some(28), 4),
        "a grow that does not fit leaves the partition as it is"
    );

    env.nmxc_sim_client.set_multicast_groups_budget(None);
    run_passes(1).await;
    let (grown_row, limit, gpus) = scaled_partition().await;
    assert_ne!(grown_row, first_row, "the partition was recreated");
    assert_eq!((limit, gpus), (Some(56), 4), "floor(3.55 * 4 GPUs) * 4");

    assign(2).await;
    run_passes(1).await;
    let (shrunk_row, limit, gpus) = scaled_partition().await;
    assert_ne!(shrunk_row, grown_row, "the partition was recreated");
    assert_eq!(
        (limit, gpus),
        (Some(28), 2),
        "back to the limit for two GPUs"
    );

    // A pass with no change leaves the partition alone.
    run_passes(1).await;
    assert_eq!(scaled_partition().await.0, shrunk_row);
}

#[crate::sqlx_test]
async fn test_create_instances_with_nvl_configs_same_logical_partition_different_domains(
    pool: sqlx::PgPool,
) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_create_instances_with_nvl_configs_same_logical_partition_different_domains as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh1 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine1 = mh1.host().rpc_machine().await;
    let m2 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_2_INFO_JSON,
        ),
    )
    .await;
    let machine2 = m2.host().rpc_machine().await;

    assert_eq!(&machine1.state, "Ready");
    assert_eq!(&machine2.state, "Ready");
    let discovery_info1 = machine1
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    let discovery_info2 = machine2
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    assert_eq!(discovery_info1.gpus.len(), 4);
    assert_eq!(discovery_info2.gpus.len(), 4);
    let gpus1: Vec<Gpu> = discovery_info1.gpus.to_vec();
    let gpus2: Vec<Gpu> = discovery_info2.gpus.to_vec();

    let mut nvl_config1 = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus1
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let mut nvl_config2 = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus2
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance1, instance1) =
        create_instance_with_nvlink_config(&env, &mh1, nvl_config1.clone(), segment_id).await;

    let (tinstance2, instance2) =
        create_instance_with_nvlink_config(&env, &m2, nvl_config2.clone(), segment_id).await;

    let machine1 = mh1.host().rpc_machine().await;
    let machine2 = m2.host().rpc_machine().await;
    assert_eq!(&machine1.state, "Assigned/Ready");
    assert_eq!(&machine2.state, "Assigned/Ready");

    let check_instance1 = tinstance1.rpc_instance().await;
    let check_instance2 = tinstance2.rpc_instance().await;
    assert_eq!(instance1.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance2.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance1, check_instance1);
    assert_eq!(instance2, check_instance2);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    // if partition_monitor did its job, we expect two new nvlink partitions to be created
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 2);

    nvl_config1.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = None;
    });
    nvl_config2.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = None;
    });
    let mut txn = pool.txn_begin().await.unwrap();
    // add or remove instance_gpus_from_logical_partition doesn't seem to update db :(
    // till we root cause that, force direct db update from here
    update_instance_nvlink_config(
        &mut txn,
        &instance1.id(),
        &InstanceNvLinkConfig::try_from(nvl_config1).unwrap(),
    )
    .await;
    update_instance_nvlink_config(
        &mut txn,
        &instance2.id(),
        &InstanceNvLinkConfig::try_from(nvl_config2).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    // if partition monitor did its job after we removed nvlink conifg from an instance, we expect
    // the nvlink partition to be deleted
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);

    // delete logical partition. As no physical partitions are present, we expect logical partition to be
    // fully deleted after we run one iteration of monitor
    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id),
            },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::forge::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: logical_ids_list.partition_ids,
        include_history: false,
    });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partitions.len(), 1);

    let clone3 = logical_partition_list.partitions[0].clone();
    assert_eq!(logical_partition_id, clone3.id.unwrap());
    assert_eq!(
        _logical_partition.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Terminating
    );

    env.run_nvl_partition_monitor_iteration().await;
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 0);
}

#[crate::sqlx_test]
async fn test_instance_update_logical_partition(pool: sqlx::PgPool) {
    // Test updating directly from partition A to partition B.
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id_1,
        logical_partition: _logical_partition_1,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id_2,
        logical_partition: _logical_partition_2,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 2);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let mut nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id_1),
                    }
                })
            })
            .collect(),
    };

    let (_tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();

    assert_eq!(
        ids_all.partition_ids.len(),
        1,
        "expected exactly one partition in DB"
    );

    let partition_id_1 = ids_all.partition_ids.first().unwrap();

    // Update the GPUs to be in the other logical partition.
    nvl_config.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = Some(logical_partition_id_2);
    });
    let mut new_config = instance.config().inner().clone();
    new_config.nvlink = Some(nvl_config);

    env.api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: instance.id().into(),
                if_version_match: None,
                config: Some(new_config),
                metadata: Some(instance.metadata().clone()),
            },
        ))
        .await
        .expect("update nvlink config request should not return an error");

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();

    assert_eq!(
        ids_all.partition_ids.len(),
        1,
        "expected exactly one partition in DB"
    );

    let partition_id_2 = ids_all.partition_ids.first().unwrap();
    assert_ne!(
        partition_id_1, partition_id_2,
        "partition 1 should have been deleted and replaced with partition 2",
    );
}

#[crate::sqlx_test]
async fn test_instance_delete_with_nvl_config(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_default_partition = Some(true);

    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    // delete the instance. This should force the partition monitor to remove gpus
    // from that instance from physical nvlink partition
    tinstance.delete().await;

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);
}

/// Every `nvlink_partitions` row, in no particular order.
async fn nvl_physical_partition_rows(
    pool: &sqlx::PgPool,
) -> Vec<model::nvl_partition::NvlPartition> {
    db::nvl_partition::find_by(pool, ObjectColumnFilter::<db::nvl_partition::IdColumn>::All)
        .await
        .expect("load nvlink_partitions")
}

/// Every `nvlink_logical_partitions` row, soft-deleted ones included.
async fn nvl_logical_partition_rows(
    pool: &sqlx::PgPool,
) -> Vec<model::nvl_logical_partition::LogicalPartition> {
    db::nvl_logical_partition::find_by(
        pool,
        ObjectColumnFilter::<db::nvl_logical_partition::IdColumn>::All,
    )
    .await
    .expect("load nvlink_logical_partitions")
}

/// One purge statement handles every logical partition marked as deleted: the
/// one a physical row in a domain the pass could not check still references is
/// kept, the unreferenced one is removed. Once the domain is reachable again,
/// the second pass that misses the stale row removes it and the purge takes
/// the partition.
#[crate::sqlx_test]
async fn test_logical_partition_purge_skips_referenced_partition(pool: sqlx::PgPool) {
    let env =
        create_partition_monitor_test_env(pool.clone(), Some(std::time::Duration::ZERO)).await;
    let mh = create_partitioned_host(&env).await;
    env.run_nvl_partition_monitor_iteration().await;
    let domain_uuid = nvl_physical_partition_rows(&pool)
        .await
        .first()
        .expect("the host's partition row")
        .domain_uuid;
    let referenced_id = create_nvl_logical_partition(&env, "referenced".to_string())
        .await
        .id;
    let unreferenced_id = create_nvl_logical_partition(&env, "unreferenced".to_string())
        .await
        .id;

    // A row in the host's domain for a partition NMX-C has forgotten. While the
    // domain is unreachable no pass can tell, so the row keeps its reference.
    let mut txn = pool.txn_begin().await.unwrap();
    let stale_row = db::nvl_partition::create(
        &model::nvl_partition::NewNvlPartition {
            id: NvLinkPartitionId::new(),
            name: model::nvl_partition::NvlPartitionName::try_from("stale".to_string()).unwrap(),
            logical_partition_id: referenced_id,
            domain_uuid,
            nmx_c_partition_id: 4242,
            multicast_groups_limit: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // Deletion checks instances, not physical rows, so both are marked.
    for id in [referenced_id, unreferenced_id] {
        env.api
            .delete_nv_link_logical_partition(tonic::Request::new(
                rpc::forge::NvLinkLogicalPartitionDeletionRequest { id: Some(id) },
            ))
            .await
            .unwrap();
    }

    async fn marked_ids(
        pool: &sqlx::PgPool,
    ) -> Vec<carbide_uuid::nvlink::NvLinkLogicalPartitionId> {
        nvl_logical_partition_rows(pool)
            .await
            .into_iter()
            .filter(model::nvl_logical_partition::is_marked_as_deleted)
            .map(|lp| lp.id)
            .collect()
    }

    env.nmxc_sim_client.set_hello_fails(true);
    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(marked_ids(&pool).await, vec![referenced_id]);
    let rows = nvl_physical_partition_rows(&pool).await;
    assert!(rows.iter().any(|row| row.id == stale_row.id), "{rows:?}");

    env.nmxc_sim_client.set_hello_fails(false);
    env.run_nvl_partition_monitor_iteration().await;
    // The unreachable pass left a null observation; the recovery pass reconciled the host.
    nvlink_observed_at(&mh, &pool).await;
    // One miss is not enough to remove the row, so the partition stays referenced.
    assert_eq!(marked_ids(&pool).await, vec![referenced_id]);
    env.run_nvl_partition_monitor_iteration().await;
    assert!(marked_ids(&pool).await.is_empty());
    let rows = nvl_physical_partition_rows(&pool).await;
    assert!(!rows.iter().any(|row| row.id == stale_row.id), "{rows:?}");
}

/// A physical partition row whose NMX-C partition no longer exists in its
/// domain is removed once two consecutive passes of its group miss it, and
/// one recorded under a domain no host belongs to any more is removed by the
/// first iteration. The live row is kept and each pass reports its removals
/// through the stale-partition gauge.
#[crate::sqlx_test]
async fn test_partition_monitor_removes_stale_physical_partition_rows(pool: sqlx::PgPool) {
    let env =
        create_partition_monitor_test_env(pool.clone(), Some(std::time::Duration::ZERO)).await;
    let mh = create_partitioned_host(&env).await;
    env.run_nvl_partition_monitor_iteration().await;
    let live_rows = nvl_physical_partition_rows(&pool).await;
    let [live_row] = live_rows.as_slice() else {
        panic!("expected the host's one partition row, got {live_rows:?}");
    };
    let domain_uuid = live_row.domain_uuid;
    let logical_partition_id = live_row
        .logical_partition_id
        .expect("the live row belongs to the host's logical partition");

    // The simulator allocates partition ids from 1 and never reaches this one,
    // so the row describes a partition NMX-C has forgotten. The second row is
    // under a domain uuid NMX-C no longer reports for any host.
    let mut txn = pool.txn_begin().await.unwrap();
    let stale_row = db::nvl_partition::create(
        &model::nvl_partition::NewNvlPartition {
            id: NvLinkPartitionId::new(),
            name: model::nvl_partition::NvlPartitionName::try_from("forgotten".to_string())
                .unwrap(),
            logical_partition_id,
            domain_uuid,
            nmx_c_partition_id: 4242,
            multicast_groups_limit: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    let old_domain_row = db::nvl_partition::create(
        &model::nvl_partition::NewNvlPartition {
            id: NvLinkPartitionId::new(),
            name: model::nvl_partition::NvlPartitionName::try_from("old-domain".to_string())
                .unwrap(),
            logical_partition_id,
            domain_uuid: NvLinkDomainId::new(),
            nmx_c_partition_id: 1,
            multicast_groups_limit: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    async fn row_ids(pool: &sqlx::PgPool) -> Vec<NvLinkPartitionId> {
        let mut ids: Vec<_> = nvl_physical_partition_rows(pool)
            .await
            .into_iter()
            .map(|row| row.id)
            .collect();
        ids.sort();
        ids
    }
    fn stale_deleted(env: &TestEnv) -> Vec<String> {
        env.test_meter
            .parsed_metrics("carbide_nvlink_partition_monitor_stale_partitions_deleted")
            .into_iter()
            .map(|(_, value)| value)
            .collect()
    }
    let mut after_first_pass = vec![live_row.id, stale_row.id];
    after_first_pass.sort();

    let observed_at = nvlink_observed_at(&mh, &pool).await;
    env.run_nvl_partition_monitor_iteration().await;
    assert!(nvlink_observed_at(&mh, &pool).await > observed_at);
    assert_eq!(
        row_ids(&pool).await,
        after_first_pass,
        "one miss removes only the unknown-domain row {:?}",
        old_domain_row.id
    );
    assert_eq!(stale_deleted(&env), vec!["1".to_string()]);

    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(
        row_ids(&pool).await,
        vec![live_row.id],
        "the second miss removes the forgotten partition's row {:?}",
        stale_row.id
    );
    assert_eq!(stale_deleted(&env), vec!["1".to_string()]);
}

/// Keep listing-recovery tests focused on the existing partition. A hidden
/// listing would otherwise let the simulator create a second partition with
/// the same GPUs, making the database's GPU-based matching ambiguous.
async fn create_partition_listing_recovery_env(pool: sqlx::PgPool) -> TestEnv {
    let mut config = common::api_fixtures::get_config();
    let nvlink_config = config
        .nvlink_config
        .as_mut()
        .expect("test config has nvlink_config");
    nvlink_config.enabled = true;
    nvlink_config.partition_monitor_full_check_interval = std::time::Duration::ZERO;
    common::api_fixtures::create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            // Allow the host's initial partition, then reject replacement creates
            // while its listing is temporarily hidden.
            nmxc_fail_after_n_creates: Some(1),
            ..TestEnvOverrides::with_config(config)
        },
    )
    .await
}

/// A partition missing from the listing a pass starts with, but back in the
/// listing taken after the pass's operations, keeps its row: NMX-C was still
/// restoring its state, not reporting the partition gone.
#[crate::sqlx_test]
async fn test_partition_monitor_keeps_row_of_partition_listed_again(pool: sqlx::PgPool) {
    let env = create_partition_listing_recovery_env(pool.clone()).await;
    create_partitioned_host(&env).await;
    env.run_nvl_partition_monitor_iteration().await;
    let live_rows = nvl_physical_partition_rows(&pool).await;
    let [live_row] = live_rows.as_slice() else {
        panic!("expected the host's one partition row, got {live_rows:?}");
    };
    let nmx_c_partition_id = u32::try_from(live_row.nmx_c_partition_id).unwrap();

    // Two passes each start with a listing that lacks the partition, which is
    // what makes its row due for removal, and each ends with one that has it.
    for _ in 0..2 {
        let listings_before = env.nmxc_sim_client.partition_info_list_calls();
        env.nmxc_sim_client
            .hide_partition_for_listings(nmx_c_partition_id, 1);
        env.run_nvl_partition_monitor_iteration().await;
        assert_eq!(
            env.nmxc_sim_client.partition_info_list_calls(),
            listings_before + 2,
            "each pass must read the initial and refreshed partition listings"
        );
    }

    let rows = nvl_physical_partition_rows(&pool).await;
    assert_eq!(rows.len(), 1, "the fixture must not create duplicate rows");
    assert_eq!(env.nmxc_sim_client.partitions().len(), 1);
    assert!(
        rows.iter().any(|row| row.id == live_row.id),
        "the row of a partition listed again must be kept, got {rows:?}"
    );
    let stale_metric = env
        .test_meter
        .parsed_metrics("carbide_nvlink_partition_monitor_stale_partitions_deleted");
    assert!(
        stale_metric.iter().all(|(_, value)| value == "0"),
        "{stale_metric:?}"
    );
}

/// A partition back in the listing taken after a pass's operations resets
/// its row's miss count even though the row was not yet due: the next pass
/// that omits the partition from both listings is its first miss, not its
/// second, and the row survives it. The pass after that is the second miss.
#[crate::sqlx_test]
async fn test_partition_monitor_refreshed_listing_resets_miss_count(pool: sqlx::PgPool) {
    let env = create_partition_listing_recovery_env(pool.clone()).await;
    create_partitioned_host(&env).await;
    env.run_nvl_partition_monitor_iteration().await;
    let live_rows = nvl_physical_partition_rows(&pool).await;
    let [live_row] = live_rows.as_slice() else {
        panic!("expected the host's one partition row, got {live_rows:?}");
    };
    let nmx_c_partition_id = u32::try_from(live_row.nmx_c_partition_id).unwrap();
    let has_live_row =
        |rows: &[model::nvl_partition::NvlPartition]| rows.iter().any(|row| row.id == live_row.id);

    // First listing omits the partition, the refreshed one has it: count reset.
    env.nmxc_sim_client
        .hide_partition_for_listings(nmx_c_partition_id, 1);
    env.run_nvl_partition_monitor_iteration().await;
    assert_eq!(
        nvl_physical_partition_rows(&pool).await.len(),
        1,
        "the fixture must not create duplicate rows"
    );
    assert_eq!(env.nmxc_sim_client.partitions().len(), 1);

    // Both listings omit it: the first miss after the reset.
    env.nmxc_sim_client
        .hide_partition_for_listings(nmx_c_partition_id, 2);
    env.run_nvl_partition_monitor_iteration().await;
    let rows = nvl_physical_partition_rows(&pool).await;
    assert!(
        has_live_row(&rows),
        "one miss after the refreshed listing must not remove the row, got {rows:?}"
    );

    // Both listings omit it again: the second miss removes the row.
    env.nmxc_sim_client
        .hide_partition_for_listings(nmx_c_partition_id, 2);
    env.run_nvl_partition_monitor_iteration().await;
    let rows = nvl_physical_partition_rows(&pool).await;
    assert!(!has_live_row(&rows), "{rows:?}");
}

#[crate::sqlx_test]
async fn test_create_instance_add_to_existing_partition(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh1 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine1 = mh1.host().rpc_machine().await;
    assert_eq!(&machine1.state, "Ready");
    let discovery_info1 = machine1
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info1.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info1.gpus.to_vec();
    println!("{gpus:?}");

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh1, nvl_config.clone(), segment_id).await;

    let machine1 = mh1.host().rpc_machine().await;
    assert_eq!(&machine1.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh1.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:4010").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;

    assert_eq!(nmxc_partitions.len(), 1);
    assert_eq!(nmxc_partitions[0].gpu_uid_list.len(), 4);

    // Now create another instance in the same logical partition and rack.
    let mh2 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_3_INFO_JSON,
        ),
    )
    .await;
    let machine2 = mh2.host().rpc_machine().await;
    assert_eq!(&machine2.state, "Ready");
    let discovery_info2 = machine2
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    assert_eq!(discovery_info2.gpus.len(), 4);

    let gpus2: Vec<Gpu> = discovery_info2.gpus.to_vec();

    let nvl_config2 = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus2
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance2, instance2) =
        create_instance_with_nvlink_config(&env, &mh2, nvl_config2.clone(), segment_id).await;

    let machine2 = mh2.host().rpc_machine().await;
    assert_eq!(&machine2.state, "Assigned/Ready");
    let check_instance2 = tinstance2.rpc_instance().await;
    assert_eq!(instance2.machine_id(), mh2.id);
    assert_eq!(instance2.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance2, check_instance2);

    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;

    assert_eq!(nmxc_partitions.len(), 1);
    assert_eq!(nmxc_partitions[0].gpu_uid_list.len(), 8);
}

#[crate::sqlx_test]
async fn test_logical_partition_delete_with_instance_config(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;
    // create two nvlink logical partitions
    let NvlLogicalPartitionFixture {
        id: logical_partition_id1,
        logical_partition: _logical_partition1,
    } = create_nvl_logical_partition(&env, "test_partition1".to_string()).await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id2,
        logical_partition: _logical_partition2,
    } = create_nvl_logical_partition(&env, "test_partition2".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 2);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    let mut nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id1),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    nvl_config.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = None;
    });
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config.clone()).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);

    // delete logical partition. As no physical partitions are present, we expect logical partition to be
    // fully deleted after we run one iteration of monitor
    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id1),
            },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::forge::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: logical_ids_list.partition_ids,
        include_history: false,
    });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partitions.len(), 2);

    env.run_nvl_partition_monitor_iteration().await;
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    // logical partition should be deleted by now, after partition moinitor ran
    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 1);

    nvl_config.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = Some(logical_partition_id2);
    });
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    // delete logical partition. As the partition monitor hasn't been run, there should not
    // be any physical partitions present, but the logical partition should not be deleted
    // as nvlink config in an instance still has reference to the logical partition
    let delete_result = env
        .api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id2),
            },
        ))
        .await;
    assert!(
        delete_result.is_err(),
        "deletion should fail while instance still references the logical partition"
    );
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 1);
}

/// An instance allocated before any monitor pass has GPUs in no NMX-C
/// partition. The ones its NVLink config omits, or lists without a logical
/// partition, must end up in the tray default partition, not stay unpartitioned.
#[crate::sqlx_test]
async fn test_unpartitioned_instance_gpus_are_parked_in_tray_partition(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;
    let gpus = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap()
        .gpus
        .clone();
    assert_eq!(gpus.len(), 4);

    let gpu_uid = |gpu: &Gpu| {
        let guid = &gpu.platform_info.as_ref().unwrap().fabric_guid;
        let guid = guid
            .strip_prefix("0x")
            .or_else(|| guid.strip_prefix("0X"))
            .unwrap_or(guid);
        u64::from_str_radix(guid, 16).unwrap()
    };

    // No monitor pass before allocation: every GPU starts outside any partition.
    // GPUs 0 and 1 go to the tenant partition, GPU 2 carries an explicit config
    // with no logical partition, and GPU 3 is omitted from the config entirely.
    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus[..3]
            .iter()
            .enumerate()
            .map(|(index, gpu)| rpc::forge::InstanceNvLinkGpuConfig {
                device_instance: gpu.platform_info.as_ref().unwrap().module_id - 1,
                logical_partition_id: (index < 2).then_some(logical_partition_id),
            })
            .collect(),
    };
    create_instance_with_nvlink_config(&env, &mh, nvl_config, segment_id).await;

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let mut nmxc_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:4010").unwrap())
        .await
        .unwrap();
    let partitions = nmxc_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: None,
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(partitions.len(), 2, "tenant and tray default partitions");

    let tray_partition = partitions
        .iter()
        .find(|partition| partition.name == "tray_partition_0")
        .expect("omitted GPUs are parked in the tray default partition");
    let tenant_partition = partitions
        .iter()
        .find(|partition| partition.name != "tray_partition_0")
        .expect("tenant partition should be created");
    let mut expected_tenant_uids: Vec<_> = gpus[..2].iter().map(gpu_uid).collect();
    let mut actual_tenant_uids = tenant_partition.gpu_uid_list.clone();
    expected_tenant_uids.sort_unstable();
    actual_tenant_uids.sort_unstable();
    assert_eq!(actual_tenant_uids, expected_tenant_uids);
    assert_eq!(
        tenant_partition.name,
        format!(
            "{logical_partition_id}{},{}",
            tenant_partition.gpu_uid_list[0], tenant_partition.gpu_uid_list[1]
        )
    );

    let mut expected_tray_uids: Vec<_> = gpus[2..].iter().map(gpu_uid).collect();
    let mut actual_tray_uids = tray_partition.gpu_uid_list.clone();
    expected_tray_uids.sort_unstable();
    actual_tray_uids.sort_unstable();
    assert_eq!(actual_tray_uids, expected_tray_uids);
}

#[crate::sqlx_test]
async fn test_subset_nvl_config_preserves_unconfigured_gpus_in_tray_partition(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;
    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;
    let gpus = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap()
        .gpus
        .clone();
    assert_eq!(gpus.len(), 4);

    let gpu_uid = |gpu: &Gpu| {
        let guid = &gpu.platform_info.as_ref().unwrap().fabric_guid;
        let guid = guid
            .strip_prefix("0x")
            .or_else(|| guid.strip_prefix("0X"))
            .unwrap_or(guid);
        u64::from_str_radix(guid, 16).unwrap()
    };

    // Establish the tray default partition before allocating the instance.
    env.run_nvl_partition_monitor_iteration().await;
    let mut nmxc_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:4010").unwrap())
        .await
        .unwrap();
    let partitions = nmxc_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: None,
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    let tray_partition = partitions
        .iter()
        .find(|partition| partition.name == "tray_partition_0")
        .expect("tray default partition should exist before instance allocation");
    assert_eq!(tray_partition.gpu_uid_list.len(), 4);

    // GPUs 0 and 1 go to the tenant partition, GPU 2 carries an explicit config
    // with no logical partition, and GPU 3 is omitted from the config entirely.
    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus[..3]
            .iter()
            .enumerate()
            .map(|(index, gpu)| rpc::forge::InstanceNvLinkGpuConfig {
                device_instance: gpu.platform_info.as_ref().unwrap().module_id - 1,
                logical_partition_id: (index < 2).then_some(logical_partition_id),
            })
            .collect(),
    };
    create_instance_with_nvlink_config(&env, &mh, nvl_config, segment_id).await;

    // Check after every pass, not only once converged: a GPU wrongly evicted from
    // the tray partition on the first pass would be parked there again on the
    // next one, hiding the eviction from a final-state check.
    for pass in 1..=2 {
        env.run_nvl_partition_monitor_iteration().await;

        let partitions = nmxc_client
            .get_partition_info_list(GetPartitionInfoListRequest {
                context: None,
                partition_id_list: vec![],
                partition_name_list: vec![],
                gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
            })
            .await
            .unwrap()
            .partition_info_list;
        assert_eq!(partitions.len(), 2, "pass {pass}");

        let tray_partition = partitions
            .iter()
            .find(|partition| partition.name == "tray_partition_0")
            .unwrap_or_else(|| panic!("pass {pass}: tray default partition should be preserved"));
        let tenant_partition = partitions
            .iter()
            .find(|partition| partition.name != "tray_partition_0")
            .unwrap_or_else(|| panic!("pass {pass}: tenant partition should be created"));

        let mut expected_tenant_uids: Vec<_> = gpus[..2].iter().map(gpu_uid).collect();
        let mut actual_tenant_uids = tenant_partition.gpu_uid_list.clone();
        expected_tenant_uids.sort_unstable();
        actual_tenant_uids.sort_unstable();
        assert_eq!(actual_tenant_uids, expected_tenant_uids, "pass {pass}");

        let mut expected_tray_uids: Vec<_> = gpus[2..].iter().map(gpu_uid).collect();
        let mut actual_tray_uids = tray_partition.gpu_uid_list.clone();
        expected_tray_uids.sort_unstable();
        actual_tray_uids.sort_unstable();
        assert_eq!(
            actual_tray_uids, expected_tray_uids,
            "pass {pass}: explicit-None and omitted GPUs stay in the tray partition"
        );
    }
}

#[crate::sqlx_test]
async fn test_create_instance_gpu_in_unknown_partition(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_unknown_partition = Some(true);
    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    // There should be an "unknown" partition in NMX-C (partition id 12345 from sim preset).
    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:4010").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(nmxc_partitions.len(), 1);

    let mh1 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON,
        ),
    )
    .await;
    let machine1 = mh1.host().rpc_machine().await;
    assert_eq!(&machine1.state, "Ready");
    let discovery_info1 = machine1
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info1.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info1.gpus.to_vec();

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh1, nvl_config.clone(), segment_id).await;

    let machine1 = mh1.host().rpc_machine().await;
    assert_eq!(&machine1.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh1.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    // Should be 2 partitions in NMX-C
    assert_eq!(nmxc_partitions.len(), 2);
    let gpu_uid_count = nmxc_partitions
        .iter()
        .find(|p| {
            p.partition_id
                .as_ref()
                .is_some_and(|id| id.partition_id != 12345)
        })
        .unwrap()
        .gpu_uid_list
        .len();
    assert_eq!(gpu_uid_count, 4);
}

// `*_use_nmxc_simulator` integration tests only run when environment variable RUN_NMXC_SIMULATOR_TESTS is set (any value).
// Before running these tests, need to have nmx_simulator running on port 9601.
// Ex: "sudo ./install_simulators.sh -p 9601 -n 1 -g nmx-c-nvlink_2.0.0_2025-04-23_01-10_internal.tar.gz  -i 127.0.0.0 -m enabled -t gb200_nvl36r1_c2g4_topology -d true"
// Also nmxc_uid_start in simulator_config.json should be set to 1000 so that GPU UIDs are assinged starting from 1000.
const RUN_NMXC_SIMULATOR_TESTS: &str = "RUN_NMXC_SIMULATOR_TESTS";

const NMXC_SIMULATOR_TLS_CA: &str = "/etc/nmx-controller/nmxc-simulator-test-ca.crt";
const NMXC_SIMULATOR_TLS_CERT: &str = "/etc/nmx-controller/nmxc-simulator-test-tls.crt";
const NMXC_SIMULATOR_TLS_CLIENT_KEY: &str = "/etc/nmx-controller/nmxc-simulator-test-tls.key";
const NMXC_SIMULATOR_TLS_AUTHORITY: &str = "nmxc-simulator.test";

fn nmxc_simulator_tests_enabled() -> bool {
    std::env::var_os(RUN_NMXC_SIMULATOR_TESTS).is_some()
}

const GB200_TRAY_4_CHASSIS_SERIAL: &str = "27XYX27000001";

/// Removes the `nvlink_nmxc_endpoints` row for `chassis_serial` so NMX-C resolution fails in tests.
async fn delete_nvlink_nmxc_endpoint(pool: &sqlx::PgPool, chassis_serial: &str) {
    let mut txn = pool
        .txn_begin()
        .await
        .expect("begin txn for nvlink_nmxc_endpoint delete");
    assert!(
        db::nvlink_nmxc_endpoints::delete(txn.as_mut(), chassis_serial)
            .await
            .expect("delete nvlink_nmxc_endpoint"),
        "nvlink_nmxc_endpoint row missing for {chassis_serial}"
    );
    txn.commit()
        .await
        .expect("commit nvlink_nmxc_endpoint delete");
}

/// Asserts the machine has a populated NVLink status observation with partition assignments.
async fn assert_machine_nvlink_observation_present(
    mh: &TestManagedHost,
    expected_gpu_count: usize,
) {
    let machine = mh.host().rpc_machine().await;
    let observation = machine
        .status
        .as_ref()
        .unwrap()
        .nvlink
        .as_ref()
        .expect("expected nvlink_status_observation to be set");
    assert_eq!(observation.gpu_status.len(), expected_gpu_count);
    for gpu_obs in &observation.gpu_status {
        assert!(
            gpu_obs.logical_partition_id.is_some(),
            "expected logical_partition_id on gpu observation"
        );
        assert!(
            gpu_obs.partition_id.is_some(),
            "expected partition_id on gpu observation"
        );
    }
}

/// Asserts `nvlink_status_observation` was cleared (null) via RPC and in the database.
async fn assert_machine_nvlink_observation_null(mh: &TestManagedHost, pool: &sqlx::PgPool) {
    let machine = mh.host().rpc_machine().await;
    assert!(
        machine.status.as_ref().unwrap().nvlink.is_none(),
        "expected null nvlink_status_observation via RPC, got {:?}",
        machine.status.as_ref().unwrap().nvlink
    );

    let db_machine = mh.host().db_machine(pool).await;
    assert!(
        db_machine.status.nvlink_status_observation.is_none(),
        "expected null nvlink_status_observation in DB, got {:?}",
        db_machine.status.nvlink_status_observation
    );
}

async fn run_create_instance_with_nvl_config_nmxc_simulator_scenario(
    pool: sqlx::PgPool,
    with_mtls: bool,
) {
    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
        nvlink_config.nmx_c_endpoint_port = Some(NMXC_SIMULATOR_PORT);
        if with_mtls {
            nvlink_config.nmx_c_tls_ca_cert_path = Some(NMXC_SIMULATOR_TLS_CA.to_string());
            nvlink_config.nmx_c_tls_client_cert_path = Some(NMXC_SIMULATOR_TLS_CERT.to_string());
            nvlink_config.nmx_c_tls_client_key_path =
                Some(NMXC_SIMULATOR_TLS_CLIENT_KEY.to_string());
            nvlink_config.nmx_c_tls_authority = Some(NMXC_SIMULATOR_TLS_AUTHORITY.to_string());
        }
    }

    let mut overrides = TestEnvOverrides::with_config(config);
    overrides.nmxc_simulator = Some(true);

    let env = common::api_fixtures::create_test_env_with_overrides(pool.clone(), overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    let mut nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    nvl_config.gpu_configs.iter_mut().for_each(|gpu| {
        gpu.logical_partition_id = None;
    });
    let mut txn = pool.txn_begin().await.unwrap();
    update_instance_nvlink_config(
        &mut txn,
        &instance.id(),
        &InstanceNvLinkConfig::try_from(nvl_config).unwrap(),
    )
    .await;
    txn.commit().await.unwrap();

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);

    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::forge::NvLinkLogicalPartitionDeletionRequest {
                id: Some(logical_partition_id),
            },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::forge::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: logical_ids_list.partition_ids,
        include_history: false,
    });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partitions.len(), 1);

    let clone3 = logical_partition_list.partitions[0].clone();
    assert_eq!(logical_partition_id, clone3.id.unwrap());
    assert_eq!(
        _logical_partition.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Terminating
    );

    env.run_nvl_partition_monitor_iteration().await;
    let request_all =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_partition_list = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_partition_list.partition_ids.len(), 0);
}

#[crate::sqlx_test]
async fn test_create_instance_with_nvl_config_use_nmxc_simulator(pool: sqlx::PgPool) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_create_instance_with_nvl_config_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }
    run_create_instance_with_nvl_config_nmxc_simulator_scenario(pool, false).await;
}

async fn seed_switch_endpoint_records(
    txn: &mut db::Transaction<'_>,
    bmc_mac: mac_address::MacAddress,
    nvos_mac: mac_address::MacAddress,
    serial_number: &str,
    switch_name: &str,
    rack_id: &RackId,
) {
    db::expected_switch::create(
        txn,
        ExpectedSwitch {
            expected_switch_id: None,
            bmc_mac_address: bmc_mac,
            nvos_interfaces: vec![model::expected_switch::ExpectedNvosInterface {
                mac_address: nvos_mac,
                is_primary: true,
            }],
            serial_number: serial_number.to_string(),
            bmc_username: "ADMIN".into(),
            bmc_password: "Pwd2023x0x0x0x7".into(),
            nvos_username: None,
            nvos_password: None,
            bmc_ip_address: Some(SWITCH_BMC_STATIC_IP),
            nvos_ip_address: Some(SWITCH_NVOS_STATIC_IP),
            metadata: Metadata {
                name: switch_name.to_string(),
                description: "Test switch for NMX-C simulator".to_string(),
                labels: Default::default(),
            },
            rack_id: Some(rack_id.clone()),
            bmc_retain_credentials: None,
        },
    )
    .await
    .expect("create expected switch");

    db::machine_interface::preallocate_bmc_machine_interface(
        txn,
        bmc_mac,
        SWITCH_BMC_STATIC_IP,
        None,
    )
    .await
    .expect("BMC machine interface");
    db::machine_interface::preallocate_machine_interface(
        txn,
        nvos_mac,
        SWITCH_NVOS_STATIC_IP,
        None,
    )
    .await
    .expect("NVOS machine interface");
}

async fn create_rack_switch_for_nmxc_simulator(env: &TestEnv, rack_id: &RackId) -> SwitchId {
    const SWITCH_SERIAL: &str = "SW-SN-001";
    let bmc_mac = EXPECTED_SWITCH_BMC_MAC_ADDRESS_POOL.allocate();
    let nvos_mac = EXPECTED_SWITCH_NVOS_MAC_ADDRESS_POOL.allocate();
    let switch_id = model::switch::switch_id::from_hardware_info(
        SWITCH_SERIAL,
        "NVIDIA",
        "Switch",
        carbide_uuid::switch::SwitchIdSource::ProductBoardChassisSerial,
        carbide_uuid::switch::SwitchType::NvLink,
    )
    .expect("switch id");

    let mut txn = env.pool.txn_begin().await.expect("begin txn");
    seed_switch_endpoint_records(
        &mut txn,
        bmc_mac,
        nvos_mac,
        SWITCH_SERIAL,
        "Switch1",
        rack_id,
    )
    .await;
    db_switch::create(
        txn.as_mut(),
        &NewSwitch {
            id: switch_id,
            config: SwitchConfig {
                name: "Switch1".to_string(),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: Some(bmc_mac),
            metadata: None,
            rack_id: Some(rack_id.clone()),
            slot_number: Some(0),
            tray_index: Some(0),
        },
    )
    .await
    .expect("create switch");

    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await
        .expect("load switch")
        .expect("switch");
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::Ready,
    )
    .await
    .expect("set switch ready");
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_fabric_manager_status(
        txn.as_mut(),
        switch_id,
        Some(&FabricManagerStatus {
            fabric_manager_state: FabricManagerState::Ok,
            addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
            reason: None,
            error_message: None,
        }),
    )
    .await
    .expect("set fabric manager status");
    db_switch::set_primary_switch_for_rack(txn.as_mut(), rack_id, &switch_id)
        .await
        .expect("set primary switch");
    txn.commit().await.expect("commit switch");

    let credentials = Credentials::UsernamePassword {
        username: "admin".to_string(),
        password: "password".to_string(),
    };
    env.test_credential_manager
        .set_credentials(
            &CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::BmcRoot {
                    bmc_mac_address: bmc_mac,
                },
            },
            &credentials,
        )
        .await
        .expect("set switch BMC credentials");
    env.test_credential_manager
        .set_credentials(
            &CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: bmc_mac,
            },
            &credentials,
        )
        .await
        .expect("set switch NVOS credentials");

    switch_id
}

#[crate::sqlx_test]
async fn test_rack_switch_create_instance_with_nvl_config_use_nmxc_simulator(pool: sqlx::PgPool) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_rack_switch_create_nvl_config_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
        nvlink_config.nmx_c_endpoint_port = Some(NMXC_SIMULATOR_PORT);
        nvlink_config.allow_insecure = true;
    }

    let mut overrides = TestEnvOverrides::with_config(config);
    overrides.nmxc_simulator = Some(true);
    let mut site_prefixes = TEST_SITE_PREFIXES.clone();
    site_prefixes.push(*FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2);
    overrides.site_prefixes = Some(site_prefixes);

    let env = common::api_fixtures::create_test_env_with_overrides(pool.clone(), overrides).await;

    create_network_segment(
        &env.api,
        "ADMIN2",
        &IpNetwork::new(
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.network(),
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.prefix(),
        )
        .unwrap()
        .to_string(),
        &FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2
            .ip()
            .to_string(),
        rpc::forge::NetworkSegmentType::Admin,
        None,
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;

    let rack_id: RackId = "rack_1".parse().expect("rack id");
    let mut txn = pool.txn_begin().await.expect("begin txn");
    TestRackDbBuilder::new()
        .with_rack_id(rack_id.clone())
        .persist(&mut txn)
        .await
        .expect("create rack");
    txn.commit().await.expect("commit rack");

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    // Switch must exist before host discovery so NMX-C endpoint resolution can use rack NVOS IP.
    let _switch_id = create_rack_switch_for_nmxc_simulator(&env, &rack_id).await;

    register_expected_switch_exploration_results(&env)
        .await
        .expect("register switch endpoint exploration mocks");

    let hardware_info_template = HardwareInfoTemplate::Custom(
        crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
    );
    insert_nvlink_nmxc_endpoint_from_managed_host(&env, &hardware_info_template).await;
    let mh_snapshot = new_host(
        &env,
        ManagedHostConfig::default()
            .with_hardware_info_template(hardware_info_template)
            .with_admin_dhcp_fallback(),
    )
    .await
    .expect("create managed host");
    let mh = TestManagedHost {
        id: mh_snapshot
            .host_snapshot
            .id
            .try_into()
            .expect("host snapshot ID should be a valid HostMachineId"),
        dpu_ids: mh_snapshot
            .dpu_snapshots
            .into_iter()
            .map(|snapshot| snapshot.id)
            .collect(),
        api: env.api.clone(),
    };

    let mut txn = pool.txn_begin().await.expect("begin txn");
    sqlx::query("UPDATE machines SET rack_id = $1 WHERE id = $2")
        .bind(rack_id.as_str())
        .bind(mh.id)
        .execute(txn.as_mut())
        .await
        .expect("set machine rack_id");
    txn.commit().await.expect("commit machine rack_id");

    let machine = mh.host().rpc_machine().await;
    assert_eq!(machine.rack_id.as_ref(), Some(&rack_id));
    assert_eq!(&machine.state, "Ready");

    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();
    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config, segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let ids_all = env
        .api
        .find_nv_link_partition_ids(tonic::Request::new(
            rpc::forge::NvLinkPartitionSearchFilter {
                name: None,
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ids_all.partition_ids.len(), 1);
}

// mTLS scenario. For this test, the simulator needs to be configured with mTLS.
// Ex: "sudo ./install_simulators.sh -p 9601 -n 1 -g nmx-c-nvlink_2.0.0_2025-04-23_01-10_internal.tar.gz  -i 127.0.0.0 -m enabled -t gb200_nvl36r1_c2g4_topology -d true -c /etc/nmx-controller/nmxc-simulator-test-tls.crt -k /etc/nmx-controller/nmxc-simulator-test-tls.key -a /etc/nmx-controller/nmxc-simulator-test-ca.crt -e mtls"
// This test uses the following harcoded mtls config:
// nmxc-simulator-test-ca.crt is the CA certificate
// nmxc-simulator-test-tls.crt is the leaf certificate
// nmxc-simulator-test-tls.key is the client key
// nmxc-simulator.test is the authority
#[crate::sqlx_test]
async fn test_create_instance_with_nvl_config_mtls_use_nmxc_simulator(pool: sqlx::PgPool) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_create_instance_with_nvl_config_mtls_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }
    run_create_instance_with_nvl_config_nmxc_simulator_scenario(pool, true).await;
}

async fn assert_switch_cert_monitor_nmxc_simulator_probe(
    pool: sqlx::PgPool,
    rotate_before_expiry: std::time::Duration,
    expected_certificates_needing_rotation: usize,
) {
    let mut config = common::api_fixtures::get_config_with_rack_profiles();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
        nvlink_config.nmx_c_endpoint_port = Some(NMXC_SIMULATOR_PORT);
        nvlink_config.nmx_c_tls_ca_cert_path = Some(NMXC_SIMULATOR_TLS_CA.to_string());
        nvlink_config.nmx_c_tls_client_cert_path = Some(NMXC_SIMULATOR_TLS_CERT.to_string());
        nvlink_config.nmx_c_tls_client_key_path = Some(NMXC_SIMULATOR_TLS_CLIENT_KEY.to_string());
        nvlink_config.nmx_c_tls_authority = Some(NMXC_SIMULATOR_TLS_AUTHORITY.to_string());
        nvlink_config.nmx_c_certificate_rotation.enabled = Some(true);
        nvlink_config
            .nmx_c_certificate_rotation
            .rotate_before_expiry = rotate_before_expiry;
    }

    let mut overrides = TestEnvOverrides::with_config(config);
    overrides.nmxc_simulator = Some(true);
    let env = common::api_fixtures::create_test_env_with_overrides(pool.clone(), overrides).await;

    let rack_id: RackId = "rack-cert-monitor".parse().expect("rack id");
    let mut txn = pool.txn_begin().await.expect("begin txn");
    TestRackDbBuilder::new()
        .with_rack_id(rack_id.clone())
        .persist(&mut txn)
        .await
        .expect("create rack");
    let rack = db_rack::find_by(
        txn.as_mut(),
        ObjectColumnFilter::One(db_rack::IdColumn, &rack_id),
    )
    .await
    .expect("load rack")
    .pop()
    .expect("rack");
    let updated = db_rack::try_update_controller_state(
        txn.as_mut(),
        &rack_id,
        rack.controller_state.version,
        rack.controller_state.version.increment(),
        &RackState::Ready,
    )
    .await
    .expect("set rack ready");
    assert_eq!(
        updated,
        db::ConditionalWrite::Applied(()),
        "rack should transition to Ready for rotation"
    );
    txn.commit().await.expect("commit rack");

    let switch_id = create_rack_switch_for_nmxc_simulator(&env, &rack_id).await;

    let result = env.run_switch_cert_monitor_iteration().await;
    assert_eq!(result.observed_endpoints, 1);
    assert_eq!(result.successful_probes, 1);
    assert_eq!(
        result.certificates_needing_rotation,
        expected_certificates_needing_rotation
    );
    assert_eq!(result.probe_errors, 0);
    assert_eq!(result.applied_updates, 0);
    assert_eq!(
        result.pending_updates,
        expected_certificates_needing_rotation
    );
    assert_eq!(result.apply_errors, 0);

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await
        .expect("load switch")
        .expect("switch");
    let rack = db_rack::find_by(&pool, ObjectColumnFilter::One(db_rack::IdColumn, &rack_id))
        .await
        .expect("load rack")
        .pop()
        .expect("rack");

    if expected_certificates_needing_rotation > 0 {
        assert!(
            switch.switch_maintenance_requested.is_none(),
            "certificate rotation should not request per-switch maintenance"
        );
        let scope = rack
            .config
            .maintenance_requested
            .as_ref()
            .expect("rack NMX cluster maintenance request");
        assert!(scope.is_full_rack());
        assert_eq!(
            scope.activities,
            vec![MaintenanceActivity::ConfigureNmxCluster]
        );
    } else {
        assert!(
            switch.switch_maintenance_requested.is_none(),
            "certificate outside the rotation window should not request switch maintenance"
        );
        assert!(
            rack.config.maintenance_requested.is_none(),
            "certificate outside the rotation window should not request rack maintenance"
        );
    }

    let rms_requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;
    assert_eq!(
        rms_requests.len(),
        0,
        "switch cert monitor should queue the rack state machine instead of calling RMS directly"
    );
}

#[crate::sqlx_test]
async fn test_switch_cert_monitor_rotates_nmxc_simulator_cert_inside_rotation_window(
    pool: sqlx::PgPool,
) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_switch_cert_monitor_rotates_nmxc_simulator_cert_inside_rotation_window as nmxc simulator tests are not enabled"
        );
        return;
    }

    assert_switch_cert_monitor_nmxc_simulator_probe(
        pool,
        std::time::Duration::from_secs(100 * 365 * 24 * 60 * 60),
        1,
    )
    .await;
}

#[crate::sqlx_test]
async fn test_switch_cert_monitor_skips_nmxc_simulator_cert_outside_rotation_window(
    pool: sqlx::PgPool,
) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_switch_cert_monitor_skips_nmxc_simulator_cert_outside_rotation_window as nmxc simulator tests are not enabled"
        );
        return;
    }

    assert_switch_cert_monitor_nmxc_simulator_probe(pool, std::time::Duration::ZERO, 0).await;
}

// This test creates two instances in the same logical partition but on different domains.
// This test relies on having two NMX-C simulator instances running on ports 9601 and 9602.
// Simulator running on port 9601 simulates a tray as defined in GB200_COMPUTE_TRAY_4_INFO_JSON.
// Simulator running on port 9602 simulates a tray as defined in GB200_COMPUTE_TRAY_5_INFO_JSON.
#[crate::sqlx_test]
async fn test_create_instance_multiple_domains_use_nmxc_simulator(pool: sqlx::PgPool) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_create_instance_multiple_domains_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_simulator = Some(true);

    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    common::api_fixtures::set_nvlink_nmxc_endpoint(&env, "27XYX27000001", "http://localhost:9601")
        .await;
    let mh4 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
        ),
    )
    .await;
    common::api_fixtures::set_nvlink_nmxc_endpoint(&env, "27ZYX27000001", "http://localhost:9602")
        .await;
    let mh5 = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_5_INFO_JSON,
        ),
    )
    .await;

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let mut nmxc_client_9601 = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .expect("create NMX-C client for domain :9601");
    let _nmxc_gpus_9601 = nmxc_client_9601
        .get_gpu_info_list(GetGpuInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            attr: GpuAttr::NmxGpuAttrAll as i32,
            num_gpus: 0,
            loc: None,
            partition_id: None,
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
            gpu_health: 0,
        })
        .await
        .expect("GetGpuInfoList on :9601")
        .gpu_info_list;
    let mut nmxc_client_9602 = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9602").expect("NMX-C endpoint URI"))
        .await
        .expect("create NMX-C client for domain :9602");
    let _nmxc_gpus_9602 = nmxc_client_9602
        .get_gpu_info_list(GetGpuInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            attr: GpuAttr::NmxGpuAttrAll as i32,
            num_gpus: 0,
            loc: None,
            partition_id: None,
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
            gpu_health: 0,
        })
        .await
        .expect("GetGpuInfoList on :9602")
        .gpu_info_list;

    let machine4 = mh4.host().rpc_machine().await;
    let machine5 = mh5.host().rpc_machine().await;

    assert_eq!(&machine4.state, "Ready");
    assert_eq!(&machine5.state, "Ready");

    let discovery_info4 = machine4
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    let discovery_info5 = machine5
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    assert_eq!(discovery_info4.gpus.len(), 4);
    assert_eq!(discovery_info5.gpus.len(), 4);

    let gpus4: Vec<Gpu> = discovery_info4.gpus.to_vec();
    let gpus5: Vec<Gpu> = discovery_info5.gpus.to_vec();

    let nvl_config5 = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus5
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let nvl_config4 = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus4
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance4, instance4) =
        create_instance_with_nvlink_config(&env, &mh4, nvl_config4.clone(), segment_id).await;
    let (tinstance5, instance5) =
        create_instance_with_nvlink_config(&env, &mh5, nvl_config5.clone(), segment_id).await;

    let machine4 = mh4.host().rpc_machine().await;
    let machine5 = mh5.host().rpc_machine().await;
    assert_eq!(&machine4.state, "Assigned/Ready");
    assert_eq!(&machine5.state, "Assigned/Ready");

    let check_instance4 = tinstance4.rpc_instance().await;
    let check_instance5 = tinstance5.rpc_instance().await;
    assert_eq!(instance4.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance5.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance4, check_instance4);
    assert_eq!(instance5, check_instance5);
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 2);
}

#[crate::sqlx_test]
async fn test_instance_delete_with_nvl_config_use_nmxc_simulator(pool: sqlx::PgPool) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_instance_delete_with_nvl_config_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_simulator = Some(true);

    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let request_logical_ids =
        tonic::Request::new(rpc::forge::NvLinkLogicalPartitionSearchFilter { name: None });

    let logical_ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_logical_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(logical_ids_list.partition_ids.len(), 1);

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config.clone(), segment_id).await;

    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Assigned/Ready");

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(instance.machine_id(), mh.id);
    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    // test getting all ids
    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });
    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 1);

    // delete the instance. This should force the partition monitor to remove gpus
    // from that instance from physical nvlink partition
    tinstance.delete().await;

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    env.run_nvl_partition_monitor_iteration().await;

    let request_all = tonic::Request::new(rpc::forge::NvLinkPartitionSearchFilter {
        name: None,
        tenant_organization_id: None,
    });

    let ids_all = env
        .api
        .find_nv_link_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 0);
}

#[crate::sqlx_test]
async fn test_managed_host_creation_with_tray_default_partition_use_nmxc_simulator(
    pool: sqlx::PgPool,
) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_instance_delete_with_nvl_config_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_simulator = Some(true);

    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;

    let _segment_id = env.create_vpc_and_tenant_segment().await;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;

    assert_eq!(&machine.state, "Ready");
    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();

    assert_eq!(discovery_info.gpus.len(), 4);

    let gpus: Vec<Gpu> = discovery_info.gpus.to_vec();

    println!("{gpus:?}");

    // Run twice to record observation.
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(nmxc_partitions.len(), 1);
    assert_eq!(nmxc_partitions[0].name, "tray_partition_1");
}

/// Verifies null `nvlink_status_observation` is written when the NMX-C endpoint cannot be resolved.
/// Verifies the NVLink config is not synced when NMX-C is unreachable.
#[crate::sqlx_test]
async fn test_null_nvlink_observation_after_nmxc_unreachable_use_nmxc_simulator(
    pool: sqlx::PgPool,
) {
    if !nmxc_simulator_tests_enabled() {
        println!(
            "skipping test_null_nvlink_observation_after_nmxc_unreachable_use_nmxc_simulator as nmxc simulator tests are not enabled"
        );
        return;
    }

    let mut config = common::api_fixtures::get_config();
    if let Some(nvlink_config) = config.nvlink_config.as_mut() {
        nvlink_config.enabled = true;
    }

    let mut test_overrides = TestEnvOverrides::with_config(config);
    test_overrides.nmxc_simulator = Some(true);

    let env =
        common::api_fixtures::create_test_env_with_overrides(pool.clone(), test_overrides).await;

    let segment_id = env.create_vpc_and_tenant_segment().await;

    let NvlLogicalPartitionFixture {
        id: logical_partition_id,
        logical_partition: _logical_partition,
    } = create_nvl_logical_partition(&env, "test_partition".to_string()).await;

    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(
            crate::tests::common::api_fixtures::host::GB200_COMPUTE_TRAY_4_INFO_JSON,
        ),
    )
    .await;
    let machine = mh.host().rpc_machine().await;
    assert_eq!(&machine.state, "Ready");

    let discovery_info = machine
        .status
        .as_ref()
        .unwrap()
        .discovery_info
        .as_ref()
        .unwrap();
    assert_eq!(discovery_info.gpus.len(), 4);

    let nvl_config = rpc::forge::InstanceNvLinkConfig {
        gpu_configs: discovery_info
            .gpus
            .iter()
            .filter_map(|gpu| {
                gpu.platform_info.as_ref().map(|platform_info| {
                    rpc::forge::InstanceNvLinkGpuConfig {
                        device_instance: platform_info.module_id - 1,
                        logical_partition_id: Some(logical_partition_id),
                    }
                })
            })
            .collect(),
    };

    let (tinstance, instance) =
        create_instance_with_nvlink_config(&env, &mh, nvl_config, segment_id).await;

    assert_eq!(instance.status().tenant(), rpc::TenantState::Ready);

    env.run_nvl_partition_monitor_iteration().await;
    env.run_nvl_partition_monitor_iteration().await;

    let ids_all = env
        .api
        .find_nv_link_partition_ids(tonic::Request::new(
            rpc::forge::NvLinkPartitionSearchFilter {
                name: None,
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ids_all.partition_ids.len(), 1);

    let mut nmxc_sim_client = env
        .nmxc_sim
        .create_client(libnmxc::Endpoint::new("http://localhost:9601").expect("NMX-C endpoint URI"))
        .await
        .unwrap();
    let nmxc_partitions = nmxc_sim_client
        .get_partition_info_list(GetPartitionInfoListRequest {
            context: Some(libnmxc::nmxc_model::Context {
                context: String::new(),
            }),
            partition_id_list: vec![],
            partition_name_list: vec![],
            gateway_id: libnmxc::NMX_C_GATEWAY_ID.into(),
        })
        .await
        .unwrap()
        .partition_info_list;
    assert_eq!(nmxc_partitions.len(), 1);

    assert_machine_nvlink_observation_present(&mh, 4).await;

    let instance = tinstance.rpc_instance().await;
    let instance_status = instance.status();
    let nvl_status = instance_status.inner().nvlink.as_ref().unwrap();
    assert_eq!(nvl_status.configs_synced(), rpc::SyncState::Synced);

    delete_nvlink_nmxc_endpoint(&pool, GB200_TRAY_4_CHASSIS_SERIAL).await;

    env.run_nvl_partition_monitor_iteration().await;

    assert_machine_nvlink_observation_null(&mh, &pool).await;

    let instance_after_failure = tinstance.rpc_instance().await;
    let instance_status_after_failure = instance_after_failure.status();
    let nvlink_status_after_failure = instance_status_after_failure
        .inner()
        .nvlink
        .as_ref()
        .expect("expected nvlink status after monitor iteration");
    assert_ne!(
        nvlink_status_after_failure.configs_synced(),
        rpc::SyncState::Synced,
        "nvlink config must not remain Synced when NMX-C is unreachable"
    );
}
