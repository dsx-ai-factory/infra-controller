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

use carbide_uuid::machine::{MachineIdSource, MachineType};
use model::hardware_info::{DpuData, DpuHostPf};
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{CURRENT_STATE_MODEL_VERSION, DpuInitStates};
use model::network_segment::NetworkSegmentControllerState;

use super::*;

/// Supplies one unallocated BF4 host with leased provisional networking so repairs exercise real
/// address ownership.
struct HostPfFixture {
    host_id: HostMachineId,
    dpu_id: DpuMachineId,
    old_interface: MachineInterfaceSnapshot,
    state_version: ConfigVersion,
    network_version: ConfigVersion,
    hardware_info: HardwareInfo,
    plan: HostPfInterfacePlan,
}

/// Commits a provisional host/DPU link and authenticated corrected MAC so repair tests share
/// eligible initialization and real address ownership.
///
/// # Arguments
///
/// - `pool`: Isolated test database used to commit the provisional links and accepted PF inventory.
async fn fixture(pool: &sqlx::PgPool) -> Result<HostPfFixture, Box<dyn std::error::Error>> {
    let host_id: HostMachineId =
        MachineId::new(MachineIdSource::Tpm, [0x91; 32], MachineType::Host)
            .try_into()
            .expect("host ID");
    let dpu_id: DpuMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x92; 32],
        MachineType::Dpu,
    )
    .try_into()
    .expect("DPU ID");
    let state = ManagedHostState::DPUInit {
        dpu_states: DpuInitStates {
            states: HashMap::from([(dpu_id, DpuInitState::WaitingForNetworkConfig)]),
        },
    };
    let old_mac = MacAddress::new([2, 0, 0, 0, 0x91, 1]);
    let corrected_mac = MacAddress::new([2, 0, 0, 0, 0x91, 2]);
    let hardware_info = HardwareInfo {
        dpu_info: Some(DpuData {
            part_number: "900-9D4B4-CWAA-TSA".to_string(), // BF4 requires authenticated PF facts.
            factory_mac_address: old_mac.to_string(),
            host_pfs: vec![DpuHostPf {
                pci_controller_id: 1,
                pf_id: 0,
                mac_address: corrected_mac,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    // Create both machines and a ready Admin segment before leasing the provisional host link.
    let mut txn = pool.begin().await?;
    for id in [host_id.to_machine_id(), dpu_id.to_machine_id()] {
        crate::machine::create(
            &mut txn,
            None,
            &id,
            state.clone(),
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
    }
    let segment = crate::network_segment::persist(
        crate::test_support::network_segment::admin_segment(
            "host-pf-admin",
            "192.0.2.0/24",
            "192.0.2.1",
            3,
        ),
        &mut txn,
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    // Lease the factory-MAC link and associate it with the host and DPU to model provisional Admin
    // networking.
    let old_interface = create(
        &mut txn,
        &[segment],
        &old_mac,
        true,
        AddressSelectionStrategy::NextAvailableIp,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &old_interface.id,
        MachineInterfaceAssociation::Machine(host_id.to_machine_id()),
        &mut txn,
    )
    .await?;
    associate_interface_with_dpu_machine(&old_interface.id, dpu_id.as_machine_id(), &mut txn)
        .await?;
    set_boot_interface_id(old_mac, "NIC.Old", &mut txn).await?;
    // Record accepted PF facts separately from topology because discovery data alone cannot
    // authorize repair.
    crate::machine_topology::create_or_update(&mut txn, dpu_id.as_machine_id(), &hardware_info)
        .await?;
    crate::machine_topology::record_dpu_host_pfs(&mut txn, &dpu_id, &hardware_info, 1).await?;

    // Give the provisional link independent automatic boot and networking decisions to model
    // Explorer ingestion.
    crate::machine_desired_boot_interface::set(
        &mut txn,
        &host_id,
        &MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
            mac_address: old_mac,
            interface_id: "NIC.Old".to_string(),
        }),
        BootInterfaceSelectionSource::RedfishSerialNumber,
    )
    .await?;
    crate::machine_interface::set_primary_interface_selection(
        &mut txn,
        &host_id,
        BootInterfaceSelectionSource::RedfishSerialNumber,
        true,
    )
    .await?;
    let host = crate::machine::find_one(&mut *txn, &host_id, MachineSearchConfig::default())
        .await?
        .expect("host");
    txn.commit().await?;
    Ok(HostPfFixture {
        host_id,
        dpu_id,
        old_interface,
        state_version: host.state.version,
        network_version: host.network_config.version,
        hardware_info,
        plan: HostPfInterfacePlan {
            links: vec![RegisteredHostPf {
                dpu_id,
                mac_address: corrected_mac,
                boot_interface_id: None,
            }],
            network_primary_mac: corrected_mac,
            network_selection_source: BootInterfaceSelectionSource::RedfishSerialNumber,
            boot_target: MachineBootInterfaceTarget::MacOnly(corrected_mac),
            boot_selection_source: BootInterfaceSelectionSource::RedfishSerialNumber,
            // Baseline repair has no current report ID for stored intent.
            reported_desired_boot_interface: None,
        },
    })
}

/// Writes a PF Redfish ID only to its admitted interface when DHCPv6 creates a same-MAC observation
/// after repair's last lookup, preventing changes to an unlocked row on another segment.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_does_not_enrich_a_concurrent_cross_segment_observation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Give PF creation a domain-reference gate while the observation uses a separate domain-free
    // IPv6 segment.
    let fixture = fixture(&pool).await?;
    let corrected_mac = fixture.plan.network_primary_mac;
    let mut setup = pool.begin().await?;
    let domain =
        crate::dns::domain::persist(model::dns::NewDomain::new("pf-repair.example"), &mut setup)
            .await?;
    sqlx::query("UPDATE network_segments SET subdomain_id = $2 WHERE id = $1")
        .bind(fixture.old_interface.segment_id)
        .bind(domain.id)
        .execute(&mut *setup)
        .await?;
    let mut observation_segment = crate::test_support::network_segment::admin_segment(
        "concurrent-observation",
        "2001:db8:77::/64",
        "2001:db8:77::1",
        3,
    );
    observation_segment.segment_type = NetworkSegmentType::HostInband;
    // IPv6 prefixes have no gateway in the database schema.
    observation_segment.prefixes[0].gateway = None;
    let observation_segment = crate::network_segment::persist(
        observation_segment,
        &mut setup,
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    setup.commit().await?;
    // Supply a current Redfish ID so the concurrent rows expose a MAC-wide metadata write.
    let mut plan = fixture.plan;
    plan.links[0].boot_interface_id = Some("NIC.Corrected.PF".to_string());
    plan.boot_target =
        MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
            mac_address: corrected_mac,
            interface_id: "NIC.Corrected.PF".to_string(),
        });
    let mut gate = pool.acquire().await?;
    // Cancellation must release the session's advisory lock instead of returning it to the pool.
    gate.close_on_drop();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended('domains:id:' || $1::text, 0))")
        .bind(domain.id)
        .execute(&mut *gate)
        .await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;

    // Pause the real repair only after its last MAC lookup; the uncommitted Admin INSERT cannot
    // appear in the observer's snapshot.
    let repair = async {
        let _admission = admin_lock_admission().await;
        let mut txn = pool.begin().await.expect("repair transaction");
        let admitted = lock_host_pf_initialization(
            &mut txn,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[corrected_mac],
        )
        .await
        .expect("PF admission")
        .expect("eligible initialization");
        assert!(
            repair_host_pf_interfaces(&mut txn, &fixture.host_id, &plan, &admitted, None)
                .await
                .expect("repair corrected PF")
        );
        let corrected_id: MachineInterfaceId = sqlx::query_scalar(
            "SELECT id FROM machine_interfaces WHERE machine_id = $1 AND mac_address = $2",
        )
        .bind(fixture.host_id)
        .bind(corrected_mac)
        .fetch_one(&mut *txn)
        .await
        .expect("corrected interface ID");
        txn.commit().await.expect("commit PF repair");
        corrected_id
    };
    // Commit the production DHCPv6 observed-row write before allowing the admitted PF INSERT to
    // finish.
    let observe = async {
        crate::test_support::postgres::wait_for_blocked_query(
            &mut crate::db_read::PgPoolReader::from(pool.clone()),
            blocker,
            "pg_advisory_xact_lock_shared",
        )
        .await;
        let mut txn = pool.begin().await.expect("observation transaction");
        let observed = find_or_create_observed_machine_interface(
            &mut txn,
            None,
            corrected_mac,
            &["2001:db8:77::1".parse().expect("IPv6 relay")],
            None,
            None,
            None,
        )
        .await
        .expect("commit-capable DHCPv6 observation");
        assert_eq!(observed.segment_id, observation_segment.id);
        assert!(observed.boot_interface_id.is_none());
        assert!(observed.machine_id.is_none());
        txn.commit().await.expect("commit anonymous observation");
        gate.close().await.expect("release PF insertion gate");
        observed.id
    };
    let (corrected_id, observed_id) =
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(repair, observe)
        })
        .await
        .expect("observation and repair complete without lock inversion");

    // Reload both persisted rows by ID so the same-MAC lookup cannot hide enrichment of the
    // unrelated observation.
    let corrected = find_one(&pool, corrected_id).await?;
    let observed = find_one(&pool, observed_id).await?;
    assert_ne!(corrected.id, observed.id);
    assert_eq!(corrected.mac_address, observed.mac_address);
    assert_eq!(
        corrected.boot_interface_id.as_deref(),
        Some("NIC.Corrected.PF")
    );
    assert_eq!(corrected.attached_dpu_machine_id, Some(fixture.dpu_id));
    assert!(observed.boot_interface_id.is_none());
    assert!(observed.machine_id.is_none());
    assert!(observed.attached_dpu_machine_id.is_none());
    assert!(observed.addresses.is_empty());
    Ok(())
}

/// Moves DHCP to the corrected MAC with MAC-only boot targeting, enriches settled PF metadata
/// without republishing networking, and keeps repeat repair and registration idempotent so
/// bootstrap data cannot undo finalization.
///
/// Preserving the network version avoids requiring another DPU acknowledgment for ID or source
/// enrichment.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_moves_dhcp_and_repeated_registration_retains_corrected_link(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep the old Redfish ID distinct, and model a migrated primary whose decision time is
    // unknown.
    let mut fixture = fixture(&pool).await?;
    fixture.plan.network_selection_source = BootInterfaceSelectionSource::LegacyUnknown;
    sqlx::query("UPDATE machine_interfaces SET primary_selection_source = 'legacy_unknown', primary_selection_updated_at = NULL WHERE id = $1")
        .bind(fixture.old_interface.id).execute(&pool).await?;
    let before = crate::machine::find_one(&pool, &fixture.host_id, MachineSearchConfig::default())
        .await?
        .expect("host before repair")
        .config
        .primary_interface_selection;
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");

    // Commit one repair before reading the persisted rows through the normal find APIs.
    assert!(
        repair_host_pf_interfaces(
            &mut txn,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?
    );
    txn.commit().await?;
    drop(admission);
    let mut read = pool.begin().await?;
    let corrected = find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
        .await?
        .remove(0);
    let retired = find_one(&mut *read, fixture.old_interface.id).await?;
    let host =
        crate::machine::find_one(&mut *read, &fixture.host_id, MachineSearchConfig::default())
            .await?
            .expect("host");
    assert_eq!(corrected.machine_id, Some(fixture.host_id.to_machine_id()));
    assert_eq!(corrected.attached_dpu_machine_id, Some(fixture.dpu_id));
    assert!(corrected.primary_interface);
    assert_eq!(corrected.addresses, fixture.old_interface.addresses);
    assert!(corrected.boot_interface_id.is_none());
    assert!(!retired.primary_interface);
    assert!(retired.addresses.is_empty());
    assert!(retired.attached_dpu_machine_id.is_none());
    assert_eq!(retired.boot_interface_id.as_deref(), Some("NIC.Old"));
    assert_ne!(host.network_config.version, fixture.network_version);
    // A corrected PF changes the MAC while preserving the selected DPU and its unknown legacy
    // decision time.
    assert_eq!(host.config.primary_interface_selection, before);
    assert!(
        host.config
            .primary_interface_selection
            .expect("migrated decision")
            .updated_at
            .is_none()
    );
    // Inspect both physical rows so a machine-level value cannot mask a missing transfer or stale
    // authority.
    assert_eq!(
        persisted_primary_selection(&mut read, corrected.id).await?,
        before
    );
    assert!(
        persisted_primary_selection(&mut read, retired.id)
            .await?
            .is_none()
    );
    assert_eq!(
        crate::machine_desired_boot_interface::get(&mut *read, &fixture.host_id)
            .await?
            .expect("desired")
            .value,
        fixture.plan.boot_target
    );
    read.commit().await?;

    // Supply a report-resolved Redfish ID and UEFI selection sources while retaining the settled PF
    // MAC.
    fixture.plan.links[0].boot_interface_id = Some("NIC.Corrected.1".to_string());
    fixture.plan.network_selection_source = BootInterfaceSelectionSource::RedfishUefiPci;
    fixture.plan.boot_target =
        MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
            mac_address: fixture.plan.network_primary_mac,
            interface_id: "NIC.Corrected.1".to_string(),
        });
    fixture.plan.boot_selection_source = BootInterfaceSelectionSource::RedfishUefiPci;

    // Commit metadata changes under the same production locks used for the initial network repair.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    assert!(
        repair_host_pf_interfaces(
            &mut txn,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?
    );
    txn.commit().await?;
    drop(admission);

    // Reload the interface and host to prove metadata persisted without another network publication
    // or lease move.
    let mut read = pool.begin().await?;
    let enriched = find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
        .await?
        .remove(0);
    let enriched_host =
        crate::machine::find_one(&mut *read, &fixture.host_id, MachineSearchConfig::default())
            .await?
            .expect("host after metadata enrichment");
    assert_eq!(enriched.id, corrected.id);
    assert_eq!(enriched.mac_address, corrected.mac_address);
    assert_eq!(enriched.machine_id, corrected.machine_id);
    assert_eq!(
        enriched.attached_dpu_machine_id,
        corrected.attached_dpu_machine_id
    );
    assert_eq!(enriched.primary_interface, corrected.primary_interface);
    assert_eq!(enriched.addresses, corrected.addresses);
    assert_eq!(
        enriched.boot_interface_id.as_deref(),
        Some("NIC.Corrected.1")
    );
    let primary_selection = enriched_host
        .config
        .primary_interface_selection
        .expect("enriched primary decision");
    assert_eq!(
        primary_selection.source,
        fixture.plan.network_selection_source
    );
    assert!(primary_selection.updated_at.is_some());
    assert_eq!(
        persisted_primary_selection(&mut read, enriched.id).await?,
        Some(primary_selection)
    );
    let desired = enriched_host
        .config
        .desired_boot_interface
        .as_ref()
        .expect("enriched desired target");
    assert_eq!(desired.value, fixture.plan.boot_target);
    assert_eq!(
        desired.version.version_nr(),
        host.config
            .desired_boot_interface
            .as_ref()
            .expect("settled desired target")
            .version
            .version_nr()
            + 1
    );
    assert_eq!(
        enriched_host
            .config
            .boot_interface_selection
            .expect("enriched boot decision")
            .source,
        fixture.plan.boot_selection_source
    );
    assert_eq!(
        enriched_host.network_config.version,
        host.network_config.version
    );
    read.commit().await?;

    // A later repair and create_host_machine_dpu_interface_proactively must preserve this
    // networking version and association with factory-MAC hardware info.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    assert!(
        !repair_host_pf_interfaces(
            &mut txn,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?
    );
    let registration_link = create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&fixture.hardware_info),
        fixture.dpu_id.as_machine_id(),
        false,
        None,
        true,
    )
    .await?;
    assert_eq!(registration_link.id, corrected.id);
    txn.commit().await?;
    drop(admission);
    let mut read = pool.begin().await?;
    let unchanged =
        crate::machine::find_one(&mut *read, &fixture.host_id, MachineSearchConfig::default())
            .await?
            .expect("host");
    assert_eq!(
        unchanged.network_config.version,
        host.network_config.version
    );
    assert!(
        find_one(&mut *read, fixture.old_interface.id)
            .await?
            .attached_dpu_machine_id
            .is_none()
    );
    read.commit().await?;
    Ok(())
}

/// Rejects two registered DPUs claiming the same host PF MAC without persisting interface,
/// allocation or selection changes, preventing one DPU from taking the other's corrected link.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_rejects_shared_mac_across_registered_dpus_without_mutation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Add a second provisional DPU link while retaining the fixture's leased primary and boot
    // decision.
    let mut fixture = fixture(&pool).await?;
    let second_dpu: DpuMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x94; 32],
        MachineType::Dpu,
    )
    .try_into()
    .expect("second DPU ID");
    let dpu_ids = [fixture.dpu_id, second_dpu];
    let waiting_state = ManagedHostState::DPUInit {
        dpu_states: DpuInitStates {
            states: dpu_ids
                .into_iter()
                .map(|id| (id, DpuInitState::WaitingForNetworkConfig))
                .collect(),
        },
    };
    let shared_mac = fixture.plan.network_primary_mac;
    let second_factory_mac = MacAddress::new([2, 0, 0, 0, 0x91, 3]);
    let mut setup = pool.begin().await?;
    crate::machine::create(
        &mut setup,
        None,
        second_dpu.as_machine_id(),
        waiting_state.clone(),
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let segment = load_admin_segments(&mut setup).await?.remove(0);
    let second_interface = create_without_addresses(
        &mut setup,
        &segment,
        &second_factory_mac,
        false,
        InterfaceType::Data,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &second_interface.id,
        MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
        &mut setup,
    )
    .await?;
    associate_interface_with_dpu_machine(
        &second_interface.id,
        second_dpu.as_machine_id(),
        &mut setup,
    )
    .await?;

    // Accept the same configured PF MAC for a distinct DPU through the per-DPU inventory writer.
    let mut second_hardware = fixture.hardware_info.clone();
    second_hardware
        .dpu_info
        .as_mut()
        .expect("second DPU facts")
        .factory_mac_address = second_factory_mac.to_string();
    crate::machine_topology::create_or_update(
        &mut setup,
        second_dpu.as_machine_id(),
        &second_hardware,
    )
    .await?;
    assert!(
        crate::machine_topology::record_dpu_host_pfs(&mut setup, &second_dpu, &second_hardware, 1)
            .await?
    );
    crate::machine::update_state(&mut setup, &fixture.host_id, &waiting_state).await?;
    setup.commit().await?;
    // Build the plan from both accepted assignments while keeping their DPU IDs distinct.
    fixture.plan.links.push(RegisteredHostPf {
        dpu_id: second_dpu, // Distinct DPUs make the shared MAC the only duplicate assignment.
        ..fixture.plan.links[0].clone()
    });

    // Reload accepted mappings and the current host token before capturing every row repair could
    // change.
    let machine_ids = [
        fixture.host_id.to_machine_id(),
        fixture.dpu_id.to_machine_id(),
        second_dpu.to_machine_id(),
    ];
    let mut read = pool.begin().await?;
    let topologies =
        crate::machine_topology::find_latest_by_machine_ids(&mut *read, &dpu_ids).await?;
    for dpu_id in &dpu_ids {
        let inventory = topologies
            .get(dpu_id)
            .and_then(|topology| topology.dpu_host_pf_inventory.as_ref())
            .expect("accepted PF inventory");
        assert_eq!(
            inventory.host_pfs,
            fixture
                .hardware_info
                .dpu_info
                .as_ref()
                .expect("PF facts")
                .host_pfs
        );
    }
    let host = crate::machine::find_one(&mut *read, &fixture.host_id, Default::default())
        .await?
        .expect("two-DPU host");
    assert_eq!(host.state.value, waiting_state);
    let query = "SELECT jsonb_build_object(
        'interfaces', (SELECT jsonb_agg(to_jsonb(i) ORDER BY i.id) FROM machine_interfaces i
            WHERE i.machine_id = ANY($1) OR i.attached_dpu_machine_id = ANY($1) OR i.mac_address = $2),
        'allocations', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM machine_interface_addresses a
            JOIN machine_interfaces i ON i.id = a.interface_id WHERE i.machine_id = ANY($1)),
        'boot', (SELECT to_jsonb(b) FROM machine_boot_interfaces b WHERE b.machine_id = $3),
        'machine_versions', (SELECT jsonb_agg(jsonb_build_object('id', m.id, 'controller_state', m.controller_state,
            'controller_state_version', m.controller_state_version, 'network_config_version', m.network_config_version,
            'version', m.version) ORDER BY m.id) FROM machines m WHERE m.id = ANY($1)))";
    let before: serde_json::Value = sqlx::query_scalar(query)
        .bind(&machine_ids[..])
        .bind(shared_mac)
        .bind(fixture.host_id)
        .fetch_one(&mut *read)
        .await?;
    read.commit().await?;

    // Acquire the production initialization locks before submitting the two-DPU plan with its
    // shared MAC.
    let admission = admin_lock_admission().await;
    let mut repair = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut repair,
        &fixture.host_id,
        host.state.version,
        &dpu_ids,
        &[shared_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    let error = repair_host_pf_interfaces(
        &mut repair,
        &fixture.host_id,
        &fixture.plan,
        &admitted_interface_ids,
        None,
    )
    .await
    .expect_err("shared registered MAC");
    assert!(matches!(error, DatabaseError::FailedPrecondition(message)
        if message == "duplicate registered host PF assignment"));
    repair.rollback().await?;
    drop(admission);

    // Reload full persisted rows to include allocation ownership, both selection timestamps and all
    // machine versions.
    let after: serde_json::Value = sqlx::query_scalar(query)
        .bind(&machine_ids[..])
        .bind(shared_mac)
        .bind(fixture.host_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(after, before);
    let mut read = pool.begin().await?;
    assert!(
        find_by_mac_address(&mut *read, shared_mac)
            .await?
            .is_empty()
    );
    read.rollback().await?;
    Ok(())
}

/// Rolls back conflicting ownership and preserves Static allocations and independent Operator
/// intent when a later repair succeeds, preventing cross-host MAC adoption and boot-intent loss.
/// A blank predicted ID must leave Operator MAC-only intent usable without blocking PF repair.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_preserves_static_and_operator_intent_and_rolls_back_conflicts(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Convert the bootstrap lease to Static and place the corrected MAC on a different host.
    let fixture = fixture(&pool).await?;
    let mut setup = pool.begin().await?;
    sqlx::query(
        "UPDATE machine_interface_addresses SET allocation_type = $1 WHERE interface_id = $2",
    )
    .bind(AllocationType::Static)
    .bind(fixture.old_interface.id)
    .execute(&mut *setup)
    .await
    .map_err(|error| DatabaseError::new("static fixture", error))?;
    // Choose a MAC distinct from both PFs so repair must preserve an independent Operator boot
    // selection.
    let operator_target =
        MachineBootInterfaceTarget::MacOnly(MacAddress::new([2, 0, 0, 0, 0x91, 9]));
    crate::machine_desired_boot_interface::set(
        &mut setup,
        &fixture.host_id,
        &operator_target,
        BootInterfaceSelectionSource::Operator,
    )
    .await?;
    // Retain an unusable predicted ID for the selected Operator MAC to exercise optional
    // enrichment without changing its boot intent.
    crate::predicted_machine_interface::create(
        NewPredictedMachineInterface {
            machine_id: &fixture.host_id,
            mac_address: operator_target.mac_address(),
            expected_network_segment_type: NetworkSegmentType::HostInband,
            boot_interface_id: Some(" \t "), // Legacy publication could retain a blank ID.
            primary_interface: false,
        },
        &mut setup,
    )
    .await?;
    let foreign_id = MachineId::new(MachineIdSource::Tpm, [0x93; 32], MachineType::Host);
    crate::machine::create(
        &mut setup,
        None,
        &foreign_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let segment = load_admin_segments(&mut setup).await?.remove(0);
    let conflicting = create_without_addresses(
        &mut setup,
        &segment,
        &fixture.plan.network_primary_mac,
        false,
        InterfaceType::Data,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &conflicting.id,
        MachineInterfaceAssociation::Machine(foreign_id),
        &mut setup,
    )
    .await?;
    setup.commit().await?;

    // Reject before publishing any repaired rows or desired boot generation.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    let error = repair_host_pf_interfaces(
        &mut txn,
        &fixture.host_id,
        &fixture.plan,
        &admitted_interface_ids,
        None,
    )
    .await
    .expect_err("foreign target");
    assert!(matches!(error, DatabaseError::FailedPrecondition(_)));
    txn.rollback().await?;
    drop(admission);
    // Reload persisted ownership, primary, networking version, and boot intent after the caller's
    // explicit rollback.
    let mut read = pool.begin().await?;
    assert!(
        find_one(&mut *read, fixture.old_interface.id)
            .await?
            .primary_interface
    );
    assert_eq!(
        find_one(&mut *read, conflicting.id).await?.machine_id,
        Some(foreign_id)
    );
    assert_eq!(
        crate::machine::get_network_config(&mut *read, fixture.host_id.as_machine_id())
            .await?
            .version,
        fixture.network_version
    );
    assert_eq!(
        crate::machine_desired_boot_interface::get(&mut *read, &fixture.host_id)
            .await?
            .expect("desired")
            .value,
        operator_target
    );
    read.commit().await?;

    // Remove the conflicting assignment, then prove repair adopts that row without moving the old
    // Static address or Operator target.
    sqlx::query(
        "UPDATE machine_interfaces SET machine_id = NULL, association_type = 'None' WHERE id = $1",
    )
    .bind(conflicting.id)
    .execute(&pool)
    .await
    .map_err(|error| DatabaseError::new("release conflicting fixture", error))?;
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    assert!(
        repair_host_pf_interfaces(
            &mut txn,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?
    );
    txn.commit().await?;
    drop(admission);
    // Reload the committed repair to verify Static allocation retention, retired-link detachment,
    // and Operator intent.
    let mut read = pool.begin().await?;
    let retired = find_one(&mut *read, fixture.old_interface.id).await?;
    let adopted = find_one(&mut *read, conflicting.id).await?;
    assert_eq!(retired.addresses, fixture.old_interface.addresses);
    assert!(retired.attached_dpu_machine_id.is_none());
    let allocations =
        crate::machine_interface_address::find_for_interface(&mut *read, retired.id).await?;
    assert!(
        allocations
            .iter()
            .all(|address| address.allocation_type == AllocationType::Static)
    );
    assert!(adopted.primary_interface);
    assert!(!adopted.addresses.is_empty());
    assert_ne!(adopted.addresses, retired.addresses);
    assert_eq!(
        crate::machine_desired_boot_interface::get(&mut *read, &fixture.host_id)
            .await?
            .expect("desired")
            .value,
        operator_target
    );
    read.commit().await?;
    Ok(())
}

/// Rejects another DPU's anonymous PF, another host's predictions and anonymous BMC rows without
/// changing persisted repair data, preventing automatic PF or boot-NIC adoption from taking
/// incompatible interfaces.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_rejects_foreign_dpu_predictions_and_anonymous_bmc_rows(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    /// Selects the incompatible reference so each case isolates a PF or boot-NIC rejection during
    /// repair.
    #[derive(Clone, Copy)]
    enum Conflict {
        DpuAttachment,
        Prediction,
        Bmc,
    }

    // Vary only the target's incompatible reference; the fixture supplies eligible initialization
    // and provisional networking.
    let mut fixture = fixture(&pool).await?;
    // Create foreign machines so each conflicting reference remains valid without joining the
    // fixture's machine group.
    let foreign_host_id = MachineId::new(MachineIdSource::Tpm, [0x93; 32], MachineType::Host);
    let foreign_dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x94; 32],
        MachineType::Dpu,
    );
    let mut setup = pool.begin().await?;
    for id in [foreign_host_id, foreign_dpu_id] {
        crate::machine::create(
            &mut setup,
            None,
            &id,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
    }
    let segment = load_admin_segments(&mut setup).await?.remove(0);
    setup.commit().await?;
    // Compare persisted rows across repair rollback rather than relying on its error result alone.
    let snapshot_query = "SELECT jsonb_build_object(
        'interfaces', (SELECT jsonb_agg(to_jsonb(i) ORDER BY i.id) FROM machine_interfaces i),
        'predictions', (SELECT jsonb_agg(to_jsonb(p) ORDER BY p.id) FROM predicted_machine_interfaces p),
        'allocations', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM machine_interface_addresses a),
        'boot', (SELECT jsonb_agg(to_jsonb(b) ORDER BY b.machine_id) FROM machine_boot_interfaces b),
        'machines', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.id) FROM machines m))";

    for (scenario, conflict, separate_boot, expected_prefix) in [
        // An anonymous Admin row can still belong to another DPU, independently of host ownership.
        (
            "another DPU's PF",
            Conflict::DpuAttachment,
            false,
            "registered host PF",
        ),
        // A reservation for another host excludes a PF even when no interface row exists yet.
        (
            "foreign PF prediction",
            Conflict::Prediction,
            false,
            "host PF",
        ),
        // A separate declared boot MAC must also respect another host's reservation after PF
        // validation succeeds.
        (
            "foreign boot prediction",
            Conflict::Prediction,
            true,
            "boot MAC",
        ),
        // An unowned BMC row must not become a DPU networking PF merely because its MAC matches.
        (
            "anonymous BMC PF",
            Conflict::Bmc,
            false,
            "registered host PF",
        ),
        // The separate boot-NIC adoption path must reject BMC rows as well as the PF path.
        ("anonymous BMC boot NIC", Conflict::Bmc, true, "boot MAC"),
    ] {
        // Use a distinct declared boot MAC to reach its validation without an earlier PF conflict.
        let target_mac = if separate_boot {
            MacAddress::new([2, 0, 0, 0, 0x91, 4])
        } else {
            fixture.plan.network_primary_mac
        };
        fixture.plan.boot_target = MachineBootInterfaceTarget::MacOnly(target_mac);
        fixture.plan.boot_selection_source = if separate_boot {
            BootInterfaceSelectionSource::ExpectedMachine
        } else {
            BootInterfaceSelectionSource::RedfishSerialNumber
        };
        let mut setup = pool.begin().await?;
        let conflicting_interface = if matches!(conflict, Conflict::Prediction) {
            // Keep the reserved target absent from machine_interfaces so only prediction ownership
            // can reject it.
            crate::predicted_machine_interface::create(
                NewPredictedMachineInterface {
                    machine_id: &foreign_host_id, // Reserve the target for a different host.
                    mac_address: target_mac,
                    expected_network_segment_type: if separate_boot {
                        NetworkSegmentType::HostInband
                    } else {
                        NetworkSegmentType::Admin
                    },
                    boot_interface_id: None,
                    primary_interface: false,
                },
                &mut setup,
            )
            .await?;
            None
        } else {
            // Leave machine_id unset so host-ownership validation cannot mask the DPU or BMC check.
            let interface = create_without_addresses(
                &mut setup,
                &segment,
                &target_mac,
                false,
                if matches!(conflict, Conflict::Bmc) {
                    InterfaceType::Bmc
                } else {
                    InterfaceType::Data
                },
                None,
            )
            .await?;
            if matches!(conflict, Conflict::DpuAttachment) {
                associate_interface_with_dpu_machine(&interface.id, &foreign_dpu_id, &mut setup)
                    .await?;
            }
            Some(interface.id)
        };
        setup.commit().await?;
        // Capture the committed conflicting row or prediction before attempting repair.
        let before: serde_json::Value = sqlx::query_scalar(snapshot_query).fetch_one(&pool).await?;

        // Admit all existing target rows before asking repair to validate their associations and
        // predictions.
        let admission = admin_lock_admission().await;
        let mut repair = pool.begin().await?;
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut repair,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac, target_mac],
        )
        .await?
        .expect("eligible repair with admitted conflicting target");
        let error = repair_host_pf_interfaces(
            &mut repair,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await
        .expect_err(scenario);
        // Require the intended target validation instead of accepting an unrelated repair failure.
        assert!(
            matches!(error, DatabaseError::FailedPrecondition(ref message)
                if message.starts_with(expected_prefix) && message.contains(&target_mac.to_string())),
            "{scenario}: {error:?}"
        );
        repair.rollback().await?;
        drop(admission);

        // Reload every affected table to prove rejection preserved networking, boot intent and
        // foreign references.
        let after: serde_json::Value = sqlx::query_scalar(snapshot_query).fetch_one(&pool).await?;
        assert_eq!(after, before, "{scenario}");
        let mut read = pool.begin().await?;
        if let Some(id) = conflicting_interface {
            let unchanged = find_one(&mut *read, id).await?;
            assert!(unchanged.machine_id.is_none(), "{scenario}");
            assert_eq!(
                unchanged
                    .attached_dpu_machine_id
                    .map(|id| id.to_machine_id()),
                matches!(conflict, Conflict::DpuAttachment).then_some(foreign_dpu_id),
                "{scenario}"
            );
        } else {
            let unchanged =
                crate::predicted_machine_interface::find_by_mac_address(&mut *read, target_mac)
                    .await?
                    .expect("foreign prediction remains");
            assert_eq!(unchanged.machine_id, foreign_host_id, "{scenario}");
        }
        read.commit().await?;

        // Remove this case's anonymous row or prediction before exercising the next independent
        // check.
        let mut cleanup = pool.begin().await?;
        sqlx::query("DELETE FROM predicted_machine_interfaces WHERE mac_address = $1")
            .bind(target_mac)
            .execute(&mut *cleanup)
            .await?;
        sqlx::query("DELETE FROM machine_interfaces WHERE mac_address = $1")
            .bind(target_mac)
            .execute(&mut *cleanup)
            .await?;
        cleanup.commit().await?;
    }
    Ok(())
}

/// Repairs PF networking despite a foreign separate declaration when Operator boot intent wins,
/// preserving the selected target and leaving unused foreign interfaces and predictions untouched.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_ignores_overridden_foreign_boot_nics(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep the owned bootstrap NIC as explicit boot intent while authenticated PF facts correct
    // networking.
    let mut fixture = fixture(&pool).await?;
    let foreign_host_id = MachineId::new(MachineIdSource::Tpm, [0x93; 32], MachineType::Host);
    let mut setup = pool.begin().await?;
    crate::machine::create(
        &mut setup,
        None,
        &foreign_host_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    crate::machine_desired_boot_interface::set(
        &mut setup,
        &fixture.host_id,
        &MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
            mac_address: fixture.old_interface.mac_address,
            interface_id: "NIC.Old".to_string(),
        }),
        BootInterfaceSelectionSource::Operator,
    )
    .await?;
    let segment = load_admin_segments(&mut setup).await?.remove(0);
    setup.commit().await?;
    let before = crate::machine::find_one(&pool, &fixture.host_id, MachineSearchConfig::default())
        .await?
        .expect("host with Operator boot intent");

    for (scenario, predicted, same_mac_owned, boot_mac) in [
        // An owned foreign NIC must not prevent initial PF correction or gain metadata from the
        // discarded declaration.
        (
            "foreign owned NIC",
            false,
            false,
            MacAddress::new([2, 0, 0, 0, 0x91, 0x71]),
        ),
        // A foreign prediction must not block subsequent idempotent repair or gain a duplicate
        // prediction.
        (
            "foreign predicted NIC",
            true,
            false,
            MacAddress::new([2, 0, 0, 0, 0x91, 0x72]),
        ),
        // Optional enrichment of an owned NIC must not update a foreign same-MAC row in another
        // segment.
        (
            "same-MAC owned NIC enrichment",
            false,
            true,
            MacAddress::new([2, 0, 0, 0, 0x91, 0x73]),
        ),
    ] {
        // Propose a separate report-resolved declaration sharing a foreign interface or
        // prediction's MAC.
        fixture.plan.boot_target =
            MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
                mac_address: boot_mac,
                interface_id: "NIC.Unused.Declaration".to_string(),
            });
        fixture.plan.boot_selection_source = BootInterfaceSelectionSource::ExpectedMachine;
        let mut setup = pool.begin().await?;
        if predicted {
            crate::predicted_machine_interface::create(
                NewPredictedMachineInterface {
                    machine_id: &foreign_host_id,
                    mac_address: boot_mac,
                    expected_network_segment_type: NetworkSegmentType::HostInband,
                    boot_interface_id: None,
                    primary_interface: false,
                },
                &mut setup,
            )
            .await?;
        } else {
            let interface = create_without_addresses(
                &mut setup,
                &segment,
                &boot_mac,
                false,
                InterfaceType::Data,
                None,
            )
            .await?;
            associate_interface_with_machine(
                &interface.id,
                MachineInterfaceAssociation::Machine(foreign_host_id),
                &mut setup,
            )
            .await?;
        }
        // Add a secondary owned NIC only when metadata enrichment must be distinguished from the
        // foreign same-MAC row.
        let owned_boot_interface = if same_mac_owned {
            let mut inband = crate::test_support::network_segment::admin_segment(
                "owned-boot-nic",
                "198.51.100.0/24",
                "198.51.100.1",
                3,
            );
            inband.segment_type = NetworkSegmentType::HostInband;
            let inband = crate::network_segment::persist(
                inband,
                &mut setup,
                NetworkSegmentControllerState::Ready,
            )
            .await?;
            let interface = create_without_addresses(
                &mut setup,
                &inband,
                &boot_mac,
                false,
                InterfaceType::Data,
                None,
            )
            .await?;
            associate_interface_with_machine(
                &interface.id,
                MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
                &mut setup,
            )
            .await?;
            Some(interface.id)
        } else {
            None
        };
        setup.commit().await?;
        let foreign_query = "SELECT jsonb_build_object(
            'interfaces', (SELECT jsonb_agg(to_jsonb(i) ORDER BY id) FROM machine_interfaces i WHERE mac_address = $1 AND machine_id = $2),
            'predictions', (SELECT jsonb_agg(to_jsonb(p) ORDER BY id) FROM predicted_machine_interfaces p WHERE mac_address = $1))";
        let foreign_before: serde_json::Value = sqlx::query_scalar(foreign_query)
            .bind(boot_mac)
            .bind(foreign_host_id)
            .fetch_one(&pool)
            .await?;

        let network_before =
            crate::machine::get_network_config(&pool, fixture.host_id.as_machine_id())
                .await?
                .version;

        // Commit repair under ordinary admission so an unused boot declaration cannot roll back
        // valid PF correction.
        let admission = admin_lock_admission().await;
        let mut repair = pool.begin().await?;
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut repair,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac, boot_mac],
        )
        .await?
        .expect("eligible PF repair");
        let repair_changed = repair_host_pf_interfaces(
            &mut repair,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?;
        repair.commit().await?;
        drop(admission);

        // Reload the corrected link and both boot fields to prove networking progressed without
        // replacing Operator authority.
        let after =
            crate::machine::find_one(&pool, &fixture.host_id, MachineSearchConfig::default())
                .await?
                .expect("host after repair");
        assert_eq!(
            after
                .config
                .desired_boot_interface
                .as_ref()
                .map(|desired| (&desired.value, desired.version)),
            before
                .config
                .desired_boot_interface
                .as_ref()
                .map(|desired| (&desired.value, desired.version)),
            "{scenario}"
        );
        assert_eq!(
            after.config.boot_interface_selection, before.config.boot_interface_selection,
            "{scenario}"
        );
        // Only the initial correction republishes networking; later no-op and metadata-only passes
        // retain its version.
        if predicted || same_mac_owned {
            assert_eq!(after.network_config.version, network_before, "{scenario}");
        } else {
            assert_ne!(after.network_config.version, network_before, "{scenario}");
        }
        if predicted {
            assert!(!repair_changed, "{scenario}");
        }
        let mut read = pool.begin().await?;
        let corrected = find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
            .await?
            .remove(0);
        assert_eq!(
            corrected.machine_id,
            Some(fixture.host_id.to_machine_id()),
            "{scenario}"
        );
        assert_eq!(
            corrected.attached_dpu_machine_id,
            Some(fixture.dpu_id),
            "{scenario}"
        );
        assert!(corrected.primary_interface, "{scenario}");
        assert_eq!(
            corrected.addresses, fixture.old_interface.addresses,
            "{scenario}"
        );
        let retired = find_one(&mut *read, fixture.old_interface.id).await?;
        assert!(retired.attached_dpu_machine_id.is_none(), "{scenario}");
        assert!(retired.addresses.is_empty(), "{scenario}");
        if let Some(id) = owned_boot_interface {
            // A safe same-host observation may enrich this row while boot authority stays with the
            // independent Operator target.
            let enriched = find_one(&mut *read, id).await?;
            assert_eq!(enriched.machine_id, Some(fixture.host_id.to_machine_id()));
            assert_eq!(
                enriched.boot_interface_id.as_deref(),
                Some("NIC.Unused.Declaration")
            );
            assert!(!enriched.primary_interface);
            assert!(enriched.attached_dpu_machine_id.is_none());
        }
        read.commit().await?;

        // Read the foreign rows again to detect adoption, ID enrichment or an extra prediction by
        // the discarded declaration.
        let foreign_after: serde_json::Value = sqlx::query_scalar(foreign_query)
            .bind(boot_mac)
            .bind(foreign_host_id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(foreign_after, foreign_before, "{scenario}");
    }
    Ok(())
}

/// Creates a secondary HostInband prediction or adopts a late anonymous boot NIC from an
/// ExpectedMachine plan while preserving DPU networking, so repair does not depend on Explorer
/// preparing the declared NIC first.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_prepares_late_declared_boot_nics_without_reselecting_networking(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Vary whether the declared NIC has leased; the fixture supplies authenticated PF facts and
    // provisional DPU networking.
    let mut fixture = fixture(&pool).await?;
    let mut inband = crate::test_support::network_segment::admin_segment(
        "late-declared-boot",
        "198.51.100.0/24",
        "198.51.100.1",
        3,
    );
    inband.segment_type = NetworkSegmentType::HostInband;
    let mut setup = pool.begin().await?;
    let inband =
        crate::network_segment::persist(inband, &mut setup, NetworkSegmentControllerState::Ready)
            .await?;
    setup.commit().await?;

    for (scenario, anonymous_lease, boot_mac, boot_interface_id) in [
        // An unleased declared NIC needs a prediction created by repair before its first DHCP.
        (
            "unleased declared NIC",
            false,
            MacAddress::new([2, 0, 0, 0, 0x91, 5]),
            "NIC.Declared.Unleased",
        ),
        // A different declared NIC leases later, so repair must adopt its existing row and demote
        // its anonymous primary flag.
        (
            "anonymous leased declared NIC",
            true,
            MacAddress::new([2, 0, 0, 0, 0x91, 6]),
            "NIC.Declared.Leased",
        ),
    ] {
        // Supply the declared boot pair directly in the repair plan without creating an Explorer
        // prediction or host association.
        fixture.plan.boot_target =
            MachineBootInterfaceTarget::Pair(model::machine_boot_interface::MachineBootInterface {
                mac_address: boot_mac,
                interface_id: boot_interface_id.to_string(),
            });
        fixture.plan.boot_selection_source = BootInterfaceSelectionSource::ExpectedMachine;
        let mut setup = pool.begin().await?;
        let leased_boot = if anonymous_lease {
            Some(
                create(
                    &mut setup,
                    std::slice::from_ref(&inband),
                    &boot_mac,
                    true,
                    AddressSelectionStrategy::NextAvailableIp,
                    None,
                )
                .await?,
            )
        } else {
            None
        };
        setup.commit().await?;
        // Verify the committed NIC remains anonymous or absent and has no prediction prepared by
        // Explorer.
        let mut read = pool.begin().await?;
        assert!(
            crate::predicted_machine_interface::find_by_mac_address(&mut *read, boot_mac)
                .await?
                .is_none(),
            "{scenario}"
        );
        if let Some(leased_boot) = &leased_boot {
            let anonymous = find_one(&mut *read, leased_boot.id).await?;
            assert!(anonymous.machine_id.is_none(), "{scenario}");
            assert!(anonymous.primary_interface, "{scenario}");
            assert!(!anonymous.addresses.is_empty(), "{scenario}");
        } else {
            assert!(
                find_by_mac_address(&mut *read, boot_mac).await?.is_empty(),
                "{scenario}"
            );
        }
        read.commit().await?;

        // Commit repair with both MACs admitted so boot-NIC preparation uses the same transaction
        // as PF correction.
        let admission = admin_lock_admission().await;
        let mut repair = pool.begin().await?;
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut repair,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac, boot_mac],
        )
        .await?
        .expect("eligible late boot-NIC repair");
        assert!(
            repair_host_pf_interfaces(
                &mut repair,
                &fixture.host_id,
                &fixture.plan,
                &admitted_interface_ids,
                None,
            )
            .await?,
            "{scenario}"
        );
        repair.commit().await?;
        drop(admission);

        // Reload the declared target and corrected PF to prove boot preparation kept networking on
        // the DPU.
        let mut read = pool.begin().await?;
        let host =
            crate::machine::find_one(&mut *read, &fixture.host_id, MachineSearchConfig::default())
                .await?
                .expect("host after late boot-NIC repair");
        assert_eq!(
            host.config
                .desired_boot_interface
                .expect("declared boot target")
                .value,
            fixture.plan.boot_target,
            "{scenario}"
        );
        assert_eq!(
            host.config
                .boot_interface_selection
                .expect("declared boot source")
                .source,
            BootInterfaceSelectionSource::ExpectedMachine,
            "{scenario}"
        );
        assert_eq!(
            host.config
                .primary_interface_selection
                .expect("DPU networking source")
                .source,
            fixture.plan.network_selection_source,
            "{scenario}"
        );
        let corrected = find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
            .await?
            .remove(0);
        assert!(corrected.primary_interface, "{scenario}");
        assert_eq!(
            corrected.attached_dpu_machine_id,
            Some(fixture.dpu_id),
            "{scenario}"
        );
        assert_eq!(
            corrected.addresses, fixture.old_interface.addresses,
            "{scenario}"
        );

        // Distinguish a new secondary prediction from adoption of the leased NIC without losing its
        // address or Redfish ID.
        if let Some(leased_boot) = leased_boot {
            let adopted = find_one(&mut *read, leased_boot.id).await?;
            assert_eq!(
                adopted.machine_id,
                Some(fixture.host_id.to_machine_id()),
                "{scenario}"
            );
            assert!(!adopted.primary_interface, "{scenario}");
            assert!(adopted.attached_dpu_machine_id.is_none(), "{scenario}");
            assert_eq!(adopted.addresses, leased_boot.addresses, "{scenario}");
            assert_eq!(
                adopted.boot_interface_id.as_deref(),
                Some(boot_interface_id),
                "{scenario}"
            );
            assert!(
                crate::predicted_machine_interface::find_by_mac_address(&mut *read, boot_mac)
                    .await?
                    .is_none(),
                "{scenario}"
            );
        } else {
            let predicted =
                crate::predicted_machine_interface::find_by_mac_address(&mut *read, boot_mac)
                    .await?
                    .expect("repair-created boot prediction");
            assert_eq!(
                predicted.machine_id,
                fixture.host_id.to_machine_id(),
                "{scenario}"
            );
            assert_eq!(
                predicted.expected_network_segment_type,
                NetworkSegmentType::HostInband,
                "{scenario}"
            );
            assert!(!predicted.primary_interface, "{scenario}");
            assert_eq!(
                predicted.boot_interface_id.as_deref(),
                Some(boot_interface_id),
                "{scenario}"
            );
            assert!(
                find_by_mac_address(&mut *read, boot_mac).await?.is_empty(),
                "{scenario}"
            );
        }
        read.commit().await?;
    }
    Ok(())
}

/// Rejects a stale controller token or changed attached DPU before HostInit publication while the
/// network version and other admission checks match, preventing stale state or membership from
/// authorizing the transition.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn publication_fence_rejects_stale_state_and_changed_dpu_membership(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Advance the controller token without leaving WaitingForNetworkConfig or changing its DPU
    // membership.
    let fixture = fixture(&pool).await?;
    let waiting_state = ManagedHostState::DPUInit {
        dpu_states: DpuInitStates {
            states: HashMap::from([(fixture.dpu_id, DpuInitState::WaitingForNetworkConfig)]),
        },
    };
    let mut setup = pool.begin().await?;
    crate::machine::update_state(&mut setup, &fixture.host_id, &waiting_state).await?;
    setup.commit().await?;
    let current = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("initializing host");
    assert_eq!(current.state.value, waiting_state);
    assert_ne!(current.state.version, fixture.state_version);
    let replacement_dpu: DpuMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x95; 32],
        MachineType::Dpu,
    )
    .try_into()
    .expect("replacement DPU ID");
    for (scenario, expected_version, attached_dpu) in [
        // An unchanged state and DPU attachment cannot make an earlier controller token current.
        (
            "stale controller token",
            fixture.state_version,
            fixture.dpu_id,
        ),
        // A current token cannot authorize HostInit publication after the actual attachment differs
        // from the snapshot's DPU.
        (
            "changed DPU membership",
            current.state.version,
            replacement_dpu,
        ),
    ] {
        if attached_dpu == replacement_dpu {
            // Replace the real interface attachment without changing the host token or its expected
            // DPUInit membership.
            let mut setup = pool.begin().await?;
            crate::machine::create(
                &mut setup,
                None,
                replacement_dpu.as_machine_id(),
                waiting_state.clone(),
                None,
                CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
            associate_interface_with_dpu_machine(
                &fixture.old_interface.id,
                replacement_dpu.as_machine_id(),
                &mut setup,
            )
            .await?;
            setup.commit().await?;
        }

        // Reload the unchanged eligible state so each rejection isolates its token or attachment
        // mismatch.
        let before = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
            .await?
            .expect("host before rejected publication");
        assert_eq!(before.state.value, waiting_state, "{scenario}");
        assert_eq!(before.state.version, current.state.version, "{scenario}");

        // Attempt HostInit publication with the snapshot's expected DPU and the current network
        // version.
        let mut publication = pool.begin().await?;
        assert!(
            !crate::machine::lock_host_init_network_config(
                &mut publication,
                &fixture.host_id,
                expected_version,
                before.network_config.version,
                &[fixture.dpu_id]
            )
            .await?,
            "{scenario}"
        );
        publication.rollback().await?;

        // Find persisted state and interfaces after rollback to prove rejection preserved
        // controller and network versions.
        let after = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
            .await?
            .expect("host after rejected publication");
        assert_eq!(after.state.value, before.state.value, "{scenario}");
        assert_eq!(after.state.version, before.state.version, "{scenario}");
        assert_eq!(
            after.network_config.version, fixture.network_version,
            "{scenario}"
        );
        let mut read = pool.begin().await?;
        let provisional = find_one(&mut *read, fixture.old_interface.id).await?;
        assert!(provisional.primary_interface, "{scenario}");
        assert_eq!(
            provisional.attached_dpu_machine_id,
            Some(attached_dpu),
            "{scenario}"
        );
        assert!(
            find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
                .await?
                .is_empty(),
            "{scenario}"
        );
        read.rollback().await?;
    }
    Ok(())
}

/// Requires FailedPrecondition for current mismatched or missing DPU states and None for stale or
/// duplicate snapshots, preserving the distinction the controller uses to avoid repeated fast
/// retries of stored inconsistencies.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_admission_distinguishes_persisted_dpu_mismatch_from_stale_snapshot(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_test_support::Outcome::{FailsWith, Yields};
    use carbide_test_support::{Case, check_cases_async};

    // Vary persisted DPU membership against the snapshot; the fixture supplies one attached DPU and
    // eligible networking.
    let fixture = fixture(&pool).await?;
    let unattached_dpu: DpuMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x96; 32],
        MachineType::Dpu,
    )
    .try_into()
    .expect("unattached DPU ID");
    let mismatch_reason = "BF4 host initialization DPU states do not match attached DPUs";
    let pool = &pool;
    let fixture = &fixture;
    check_cases_async(
        [
            // A current attachment snapshot proves the stored DPU ID itself needs correction.
            Case {
                scenario: "confirmed persisted DPU mismatch",
                input: (vec![unattached_dpu], vec![fixture.dpu_id], false),
                expect: FailsWith(mismatch_reason.to_string()),
            },
            // Missing every stored DPU state is still structural when an attached DPU remains
            // confirmed.
            Case {
                scenario: "empty persisted DPU states",
                input: (vec![], vec![fixture.dpu_id], false),
                expect: FailsWith(mismatch_reason.to_string()),
            },
            // An obsolete attachment snapshot must reload even when its IDs also disagree with
            // stored DPU states.
            Case {
                scenario: "changed attachment snapshot takes precedence",
                input: (
                    vec![unattached_dpu],
                    vec![fixture.dpu_id, unattached_dpu],
                    false,
                ),
                expect: Yields(false),
            },
            // An outdated controller token cannot diagnose the persisted mismatch from its earlier
            // state.
            Case {
                scenario: "stale state version takes precedence",
                input: (vec![unattached_dpu], vec![fixture.dpu_id], true),
                expect: Yields(false),
            },
            // Deduplication must not admit repeated snapshot entries that the stored map can
            // contain only once.
            Case {
                scenario: "duplicate snapshot DPU remains rejected",
                input: (
                    vec![fixture.dpu_id],
                    vec![fixture.dpu_id, fixture.dpu_id],
                    false,
                ),
                expect: Yields(false),
            },
        ],
        |(stored_dpus, expected_dpus, stale_version)| async move {
            // Persist this case's synchronized states without changing the actual interface
            // attachment.
            let stored_state = ManagedHostState::DPUInit {
                dpu_states: DpuInitStates {
                    states: stored_dpus
                        .into_iter()
                        .map(|id| (id, DpuInitState::WaitingForNetworkConfig))
                        .collect(),
                },
            };
            let mut setup = pool.begin().await.expect("state setup transaction");
            crate::machine::update_state(&mut setup, &fixture.host_id, &stored_state)
                .await
                .expect("persist DPU states");
            setup.commit().await.expect("commit DPU states");
            let before = crate::machine::find_one(pool, &fixture.host_id, Default::default())
                .await
                .expect("find host before admission")
                .expect("initializing host");
            assert_eq!(before.state.value, stored_state);
            // Use the earlier token only when checking that version invalidation takes precedence
            // over stored membership.
            let expected_version = if stale_version {
                fixture.state_version
            } else {
                before.state.version
            };

            // Use production lock order and roll back every rejection before observing persisted
            // state.
            let admission = admin_lock_admission().await;
            let mut repair = pool.begin().await.expect("admission transaction");
            let result = lock_host_pf_initialization(
                &mut repair,
                &fixture.host_id,
                expected_version,
                &expected_dpus,
                &[fixture.plan.network_primary_mac],
            )
            .await
            .map(|ids| ids.is_some())
            .map_err(|error| match error {
                DatabaseError::FailedPrecondition(reason) => reason,
                error => panic!("unexpected admission error: {error:?}"),
            });
            repair
                .rollback()
                .await
                .expect("roll back rejected admission");
            drop(admission);

            // Reload the host and its link to prove neither classification repairs state or
            // networking.
            let after = crate::machine::find_one(pool, &fixture.host_id, Default::default())
                .await
                .expect("find host after admission")
                .expect("unchanged initializing host");
            assert_eq!(after.state.value, stored_state);
            assert_eq!(after.state.version, before.state.version);
            assert_eq!(after.network_config.version, fixture.network_version);
            let provisional = find_one(pool, fixture.old_interface.id)
                .await
                .expect("unchanged provisional interface");
            assert_eq!(provisional.attached_dpu_machine_id, Some(fixture.dpu_id));
            result
        },
    )
    .await;
    Ok(())
}

/// Defers PF admission when discovery holds a DPU interface, then admits a fresh attempt after
/// rollback without changing networking, boot intent or links, preventing opposite interface lock
/// order from deadlocking repair.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_admission_defers_busy_dpu_interface_and_retries_without_mutation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Vary DPU interface contention; the fixture supplies eligible initialization, PF facts and
    // provisional networking.
    let fixture = fixture(&pool).await?;
    // Give the DPU-owned row the largest ID so admission locks the host link before reaching it.
    let dpu_interface_id = MachineInterfaceId::from(uuid::Uuid::max());
    sqlx::query(
        "INSERT INTO machine_interfaces
            (id, machine_id, segment_id, mac_address, primary_interface, hostname, association_type)
         VALUES ($1, $2, $3, $4, false, 'dpu-registration', 'Machine')",
    )
    .bind(dpu_interface_id)
    .bind(fixture.dpu_id)
    .bind(fixture.old_interface.segment_id)
    .bind(MacAddress::new([2, 0, 0, 0, 0x91, 3]))
    .execute(&pool)
    .await?;
    // Capture persisted networking, boot intent and links before introducing lock contention.
    let snapshot_query = "SELECT jsonb_build_object(
        'interfaces', (SELECT jsonb_agg(to_jsonb(i) ORDER BY i.id) FROM machine_interfaces i
            WHERE i.machine_id = $1 OR i.machine_id = $2 OR i.attached_dpu_machine_id = $2
                OR i.mac_address = $3),
        'allocations', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM machine_interface_addresses a
            JOIN machine_interfaces i ON i.id = a.interface_id WHERE i.machine_id = $1 OR i.machine_id = $2),
        'boot', (SELECT to_jsonb(b) FROM machine_boot_interfaces b WHERE b.machine_id = $1),
        'machines', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.id) FROM machines m WHERE m.id = $1 OR m.id = $2))";
    let before: serde_json::Value = sqlx::query_scalar(snapshot_query)
        .bind(fixture.host_id)
        .bind(fixture.dpu_id)
        .bind(fixture.plan.network_primary_mac)
        .fetch_one(&pool)
        .await?;

    // Hold only the DPU interface, matching repeat discovery without admin segment locks.
    let mut discovery = pool.begin().await?;
    lock_for_address_assignment(&mut discovery, dpu_interface_id).await?;
    let admission = admin_lock_admission().await;
    let mut repair = pool.begin().await?;

    // Bound admission while discovery holds the later interface to detect a blocking lock request.
    let admitted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        lock_host_pf_initialization(
            &mut repair,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac],
        ),
    )
    .await
    .expect("busy DPU interface must not block PF admission")?;
    // Observe contention as not admitted and roll back the failed attempt before retrying.
    assert!(admitted.is_none());
    repair.rollback().await?;

    // Acquire the earlier host link to prove rejected admission left no interface lock behind.
    sqlx::query("SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(fixture.old_interface.id)
        .execute(&mut *discovery)
        .await?;
    discovery.commit().await?;

    // Retry admission with the same snapshot after discovery releases its locks.
    let mut retry = pool.begin().await?;
    let admitted = lock_host_pf_initialization(
        &mut retry,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("PF admission must recover after interface contention");
    // Require both prior interface rows in the successful admission before committing its read-only
    // work.
    assert!(admitted.contains(&fixture.old_interface.id));
    assert!(admitted.contains(&dpu_interface_id));
    retry.commit().await?;
    drop(admission);

    // Reload persisted decisions, versions, allocations and associations after both admission
    // attempts.
    let after: serde_json::Value = sqlx::query_scalar(snapshot_query)
        .bind(fixture.host_id)
        .bind(fixture.dpu_id)
        .bind(fixture.plan.network_primary_mac)
        .fetch_one(&pool)
        .await?;
    assert_eq!(after, before);
    Ok(())
}

/// Defers repair while allocation holds the host and after an instance persists, including deleted
/// instances, so state text alone cannot authorize automatic migration.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_serializes_with_allocation_and_rejects_later_lifecycle(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = fixture(&pool).await?;
    // Mirror allocation's host-first lock and commit an instance without changing the visible
    // controller state.
    let mut allocation = pool.begin().await?;
    sqlx::query("SELECT id FROM machines WHERE id = $1 FOR UPDATE")
        .bind(fixture.host_id)
        .execute(&mut *allocation)
        .await
        .map_err(|error| DatabaseError::new("allocation host lock", error))?;
    sqlx::query("INSERT INTO instances (machine_id) VALUES ($1)")
        .bind(fixture.host_id)
        .execute(&mut *allocation)
        .await
        .map_err(|error| DatabaseError::new("instance fixture", error))?;
    let admission = admin_lock_admission().await;
    let mut repair = pool.begin().await?;
    // Bound admission while allocation retains the host so a blocking lock fails locally.
    let admitted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        lock_host_pf_initialization(
            &mut repair,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac],
        ),
    )
    .await
    .expect("allocation host lock must not block PF admission")?;
    // Observe deferred admission before releasing either transaction's locks.
    assert!(admitted.is_none());
    repair.rollback().await?;
    allocation.commit().await?;

    // Both live and deleted persisted instances reject repair after the allocation transaction
    // releases its lock.
    for deleted in [
        // A committed live instance excludes the host from unallocated initialization repair.
        false,
        // A deleted instance still records prior allocation and must not reopen automatic repair.
        true,
    ] {
        if deleted {
            sqlx::query("UPDATE instances SET deleted = clock_timestamp() WHERE machine_id = $1")
                .bind(fixture.host_id)
                .execute(&pool)
                .await
                .map_err(|error| DatabaseError::new("deleted instance fixture", error))?;
        }
        let mut repair = pool.begin().await?;
        assert!(
            lock_host_pf_initialization(
                &mut repair,
                &fixture.host_id,
                fixture.state_version,
                &[fixture.dpu_id],
                &[fixture.plan.network_primary_mac]
            )
            .await?
            .is_none()
        );
        repair.rollback().await?;
    }
    // With no instance left, use each later state's current token to exercise the phase guard
    // itself.
    sqlx::query("DELETE FROM instances WHERE machine_id = $1")
        .bind(fixture.host_id)
        .execute(&pool)
        .await?;
    for next in [
        // HostInit has already crossed the checkpoint and cannot be repaired again.
        ManagedHostState::HostInit {
            machine_state: model::machine::MachineState::EnableIpmiOverLan,
        },
        // Ready stays outside automatic initialization repair even when unallocated.
        ManagedHostState::Ready,
    ] {
        let mut setup = pool.begin().await?;
        crate::machine::update_state(&mut setup, &fixture.host_id, &next).await?;
        setup.commit().await?;
        let mut repair = pool.begin().await?;
        let current = crate::machine::find_one(
            &mut *repair,
            &fixture.host_id,
            MachineSearchConfig::default(),
        )
        .await?
        .expect("host");
        assert_eq!(current.state.value, next);
        assert!(
            lock_host_pf_initialization(
                &mut repair,
                &fixture.host_id,
                current.state.version,
                &[fixture.dpu_id],
                &[fixture.plan.network_primary_mac]
            )
            .await?
            .is_none()
        );
        repair.rollback().await?;
    }
    drop(admission);
    // Reload the provisional link and host to prove the refused admissions left interfaces and
    // networking unchanged.
    let mut read = pool.begin().await?;
    assert!(
        find_one(&mut *read, fixture.old_interface.id)
            .await?
            .primary_interface
    );
    assert!(
        find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
            .await?
            .is_empty()
    );
    assert_eq!(
        crate::machine::get_network_config(&mut *read, fixture.host_id.as_machine_id())
            .await?
            .version,
        fixture.network_version
    );
    read.commit().await?;
    Ok(())
}

/// Rejects an old networking version after repair and retains the publication lock through the
/// HostInit CAS so concurrent networking cannot invalidate the acknowledged version before
/// admission.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn host_init_fence_rejects_old_version_and_serializes_publication(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = fixture(&pool).await?;
    // Publish repaired networking before attempting admission with the pre-repair version.
    let admission = admin_lock_admission().await;
    let mut repair = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut repair,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    assert!(
        repair_host_pf_interfaces(
            &mut repair,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?
    );
    repair.commit().await?;
    drop(admission);
    let mut stale = pool.begin().await?;
    assert!(
        !crate::machine::lock_host_init_network_config(
            &mut stale,
            &fixture.host_id,
            fixture.state_version,
            fixture.network_version,
            &[fixture.dpu_id]
        )
        .await?
    );
    stale.rollback().await?;

    // Hold a fresh publication fence while a real network writer attempts to update the host.
    let mut publication = pool.begin().await?;
    let current =
        crate::machine::get_network_config(&mut *publication, fixture.host_id.as_machine_id())
            .await?;
    assert!(
        crate::machine::lock_host_init_network_config(
            &mut publication,
            &fixture.host_id,
            fixture.state_version,
            current.version,
            &[fixture.dpu_id]
        )
        .await?
    );
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *publication)
        .await
        .map_err(|error| DatabaseError::new("publication blocker", error))?;
    let writer_pool = pool.clone();
    let host_id = fixture.host_id;
    let writer = tokio::spawn(async move {
        let mut txn = writer_pool.begin().await.expect("network writer");
        let result = crate::machine::try_update_network_config(
            &mut txn,
            host_id.as_machine_id(),
            current.version,
            &current.value,
        )
        .await
        .expect("network update");
        txn.commit().await.expect("commit network update");
        result
    });
    crate::test_support::postgres::wait_for_blocked_query(
        &mut crate::db_read::PgPoolReader::from(pool.clone()),
        blocker,
        "machines",
    )
    .await;
    // Publish HostInit through the same transaction so the observed network writer waits until the
    // state change commits.
    let next = ManagedHostState::HostInit {
        machine_state: model::machine::MachineState::EnableIpmiOverLan,
    };
    assert!(matches!(
        crate::machine::try_update_controller_state(
            &mut publication,
            &fixture.host_id,
            fixture.state_version,
            fixture.state_version.increment(),
            &next
        )
        .await?,
        crate::ConditionalWrite::Applied(())
    ));
    publication.commit().await?;
    assert!(matches!(
        writer.await.expect("writer task"),
        crate::ConditionalWrite::Applied(())
    ));

    // Find persisted state to prove publication committed while the writer was serialized behind
    // it.
    let mut read = pool.begin().await?;
    let admitted =
        crate::machine::find_one(&mut *read, &fixture.host_id, MachineSearchConfig::default())
            .await?
            .expect("host");
    assert_eq!(admitted.state.value, next);
    assert!(
        find_one(&mut *read, fixture.old_interface.id)
            .await?
            .attached_dpu_machine_id
            .is_none()
    );
    read.commit().await?;
    Ok(())
}

/// Exercises stale primary-marked boot predictions against corrected BF4 networking or legacy
/// promotion so generation-specific behavior cannot silently exchange primary authority.
///
/// # Arguments
///
/// - `pool`: Isolated test database used to construct host networking and materialize the boot
///   prediction.
/// - `bf4`: Selects corrected BF4 networking in Ready when true, or the legacy BF3 fixture when
///   false.
async fn check_prediction_primary_selection(
    pool: sqlx::PgPool,
    bf4: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Vary the DPU generation while the common fixture supplies leased networking and independent
    // boot intent.
    let fixture = fixture(&pool).await?;
    let admission = admin_lock_admission().await;
    let mut setup = pool.begin().await?;
    if bf4 {
        // Finalize PF networking before Ready so the stale prediction is tested beyond the
        // initialization-only guard.
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut setup,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac],
        )
        .await?
        .expect("host PF initialization admitted");
        repair_host_pf_interfaces(
            &mut setup,
            &fixture.host_id,
            &fixture.plan,
            &admitted_interface_ids,
            None,
        )
        .await?;
        crate::machine::update_state(&mut setup, &fixture.host_id, &ManagedHostState::Ready)
            .await?;
    } else {
        // Construct the legacy predecessor without BF4 hardware or retained classification; this is
        // fixture setup, not a classification withdrawal operation.
        let mut hardware = fixture.hardware_info.clone();
        let dpu = hardware.dpu_info.as_mut().expect("legacy hardware");
        dpu.part_number = "900-9D3B6-00CV-AA0".to_string();
        dpu.host_pfs.clear();
        crate::machine_topology::set_topology_update_needed(
            &mut setup,
            fixture.dpu_id.as_machine_id(),
            true,
        )
        .await?;
        crate::machine_topology::create_or_update(
            &mut setup,
            fixture.dpu_id.as_machine_id(),
            &hardware,
        )
        .await?;
        sqlx::query(
            "UPDATE machine_topologies SET dpu_host_pf_inventory = NULL WHERE machine_id = $1",
        )
        .bind(fixture.dpu_id)
        .execute(&mut *setup)
        .await?;
    }
    assert_eq!(
        crate::machine::host_has_bf4_dpu(setup.as_mut(), &fixture.host_id).await?,
        bf4,
        "generation-specific promotion precondition"
    );
    // Give the existing primary Operator attribution so promotion exposes stale authority transfer.
    crate::machine_interface::set_primary_interface_selection(
        &mut setup,
        &fixture.host_id,
        BootInterfaceSelectionSource::Operator,
        true,
    )
    .await?;
    // Keep a primary-marked HostInband prediction beside that primary to model delayed boot-NIC
    // DHCP.
    let mut inband = crate::test_support::network_segment::admin_segment(
        "predicted-boot-nic",
        "198.51.100.0/24",
        "198.51.100.1",
        3,
    );
    inband.segment_type = NetworkSegmentType::HostInband;
    let inband =
        crate::network_segment::persist(inband, &mut setup, NetworkSegmentControllerState::Ready)
            .await?;
    let boot_mac = MacAddress::new([2, 0, 0, 0, 0x91, 9]);
    crate::predicted_machine_interface::create(
        NewPredictedMachineInterface {
            machine_id: &fixture.host_id,
            mac_address: boot_mac,
            expected_network_segment_type: NetworkSegmentType::HostInband,
            boot_interface_id: Some("NIC.Embedded.1-1-1"),
            primary_interface: true,
        },
        &mut setup,
    )
    .await?;
    setup.commit().await?;
    drop(admission);
    let before = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("host");

    // Materialize the prediction under the required segment locks, then commit its interface and
    // selection updates.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admin = load_admin_segments(&mut txn).await?.remove(0);
    let locked_segments = vec![admin.id, inband.id];
    lock_network_segments_exclusive(&mut txn, &locked_segments).await?;
    let prediction = crate::predicted_machine_interface::find_by_mac_address(&mut *txn, boot_mac)
        .await?
        .expect("prediction");
    move_predicted_machine_interface_to_machine(
        &mut txn,
        &prediction,
        "198.51.100.1".parse()?,
        None,
        &locked_segments,
        true,
    )
    .await?;
    txn.commit().await?;
    drop(admission);

    // Reload the actual primary and both decisions so a retained Operator source cannot hide behind
    // the new MAC.
    let after = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("promoted host");
    let promoted = after
        .status
        .interfaces
        .iter()
        .find(|row| row.primary_interface)
        .expect("primary");
    if bf4 {
        // An older boot prediction must leave the actual Ready networking primary and decision
        // untouched.
        let previous = before
            .status
            .interfaces
            .iter()
            .find(|row| row.primary_interface)
            .expect("previous primary");
        assert_eq!(promoted.id, previous.id);
        assert_eq!(promoted.addresses, previous.addresses);
        assert_eq!(
            after.config.primary_interface_selection,
            before.config.primary_interface_selection
        );
        let boot_nic = after
            .status
            .interfaces
            .iter()
            .find(|row| row.mac_address == boot_mac)
            .expect("adopted boot NIC");
        assert!(!boot_nic.primary_interface);
    } else {
        // Legacy promotion selects the new NIC without inheriting the previous NIC's explicit
        // authority.
        assert_eq!(promoted.mac_address, boot_mac);
        let decision = after
            .config
            .primary_interface_selection
            .expect("promoted source");
        assert_eq!(decision.source, BootInterfaceSelectionSource::LegacyUnknown);
        assert!(
            decision.updated_at
                > before
                    .config
                    .primary_interface_selection
                    .expect("Operator primary")
                    .updated_at
        );
    }
    assert_eq!(
        after.config.boot_interface_selection,
        before.config.boot_interface_selection
    );
    assert_eq!(
        after
            .config
            .desired_boot_interface
            .as_ref()
            .map(|desired| (&desired.value, desired.version)),
        before
            .config
            .desired_boot_interface
            .as_ref()
            .map(|desired| (&desired.value, desired.version))
    );
    Ok(())
}

/// Retains the existing BF2/BF3 promotion behavior while discarding the former primary's Operator
/// authority, preventing the BF4 exception from changing legacy networking semantics.
///
/// # Arguments
///
/// - `pool`: Isolated test database passed to the shared prediction-promotion assertions.
#[crate::sqlx_test]
async fn prediction_promotion_does_not_inherit_primary_operator_authority(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    check_prediction_primary_selection(pool, false).await
}

/// Ignores an older boot prediction's primary flag after BF4 initialization, preserving the
/// selected HBN link and explicit networking decision during later DHCP.
///
/// # Arguments
///
/// - `pool`: Isolated test database passed to the shared prediction-promotion assertions.
#[crate::sqlx_test]
async fn bf4_boot_prediction_preserves_networking_after_initialization(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    check_prediction_primary_selection(pool, true).await
}

/// Publishes an applicable retained ID into ExpectedMachine boot intent without reselecting its MAC
/// or source, so direct desired-target boot keeps a usable Pair and initialization can progress on
/// retry. A current ExpectedMachine declaration that resolves the same MAC also retains
/// verification, avoiding redundant boot convergence during reingestion. A competing automatic MAC
/// on the next repair cannot replace the explicit selection or reopen its generation.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_preserves_expected_boot_intent_and_enriches_retained_same_mac_id(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Reuse one host's PF and retired factory-MAC rows so the second case starts with a different
    // desired MAC.
    let mut fixture = fixture(&pool).await?;
    for (boot_mac, interface_id, current_declaration) in [
        // Select the PF before it has an owned row so protected MAC-only intent receives its
        // retained ID.
        (fixture.plan.network_primary_mac, "NIC.Retained.1", false),
        // Exercise selection publication with a newly verified MAC-only declaration on the other
        // owned NIC.
        (fixture.old_interface.mac_address, "NIC.Declared.1", true),
    ] {
        // Select a different MAC from the prior case so set cannot retain its existing complete
        // Pair.
        let mut setup = pool.begin().await?;
        let selected = crate::machine_desired_boot_interface::set(
            &mut setup,
            &fixture.host_id,
            &MachineBootInterfaceTarget::MacOnly(boot_mac),
            BootInterfaceSelectionSource::ExpectedMachine,
        )
        .await?;
        // Verify this MAC-only generation before repair so a pending Pair cannot satisfy the
        // persisted-status assertions.
        let observed_at =
            DateTime::from_timestamp(1_722_000_100, 123_000_000).expect("verification timestamp");
        assert_eq!(
            crate::machine_desired_boot_interface::mark_verified(
                &mut setup,
                &fixture.host_id,
                selected.desired.version,
                observed_at,
            )
            .await?,
            crate::ConditionalWrite::Applied(())
        );
        // Retain the selected MAC's ID for the first case's new PF row.
        crate::retained_boot_interface::upsert(&mut setup, boot_mac, interface_id).await?;
        setup.commit().await?;

        // Reload the verified MAC-only target and its selection source so the preceding case cannot
        // hide the required starting state.
        let before = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
            .await?
            .expect("host before repair");
        let previous_boot = before
            .config
            .desired_boot_interface
            .as_ref()
            .expect("ExpectedMachine MAC target");
        assert_eq!(
            previous_boot.value,
            MachineBootInterfaceTarget::MacOnly(boot_mac)
        );
        assert_eq!(before.pending_boot_interface_config_version(), None);
        assert_eq!(
            before
                .config
                .boot_interface_selection
                .expect("declared source")
                .source,
            BootInterfaceSelectionSource::ExpectedMachine
        );

        // Supply current report evidence only for the declaration case; the automatic case must use
        // retained-ID enrichment.
        fixture.plan.boot_target = if current_declaration {
            MachineBootInterfaceTarget::Pair(MachineBootInterface {
                // This is the freshly verified selected MAC, not the preceding case's Pair.
                mac_address: boot_mac,
                interface_id: interface_id.to_string(), // Newly reported ID for the selected MAC.
            })
        } else {
            MachineBootInterfaceTarget::MacOnly(boot_mac)
        };
        fixture.plan.boot_selection_source = if current_declaration {
            BootInterfaceSelectionSource::ExpectedMachine
        } else {
            BootInterfaceSelectionSource::RedfishSerialNumber
        };
        fixture.plan.reported_desired_boot_interface =
            current_declaration.then(|| MachineBootInterface {
                mac_address: boot_mac,
                interface_id: interface_id.to_string(),
            });

        // Repair under production locks with a finite retention window to enrich the existing boot
        // intent.
        let admission = admin_lock_admission().await;
        let mut txn = pool.begin().await?;
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut txn,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac, boot_mac],
        )
        .await?
        .expect("host PF initialization admitted");
        assert!(
            repair_host_pf_interfaces(
                &mut txn,
                &fixture.host_id,
                &fixture.plan,
                &admitted_interface_ids,
                Some(chrono::Duration::hours(1))
            )
            .await?
        );
        txn.commit().await?;
        drop(admission);

        // Find both the selected row and the desired target so a restored ID cannot remain confined
        // to the interface row.
        let selected_interface = find_by_mac_address(&pool, boot_mac).await?.remove(0);
        let after = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
            .await?
            .expect("host after repair");
        let desired = after
            .config
            .desired_boot_interface
            .as_ref()
            .expect("paired desired target");
        assert_eq!(
            desired.value,
            MachineBootInterfaceTarget::Pair(
                selected_interface.boot_interface().expect("restored pair")
            )
        );
        assert_eq!(
            desired.value.mac_address(),
            previous_boot.value.mac_address()
        );
        assert_eq!(desired.value.interface_id(), Some(interface_id));
        assert_eq!(
            desired.version.version_nr(),
            previous_boot.version.version_nr() + 1
        );
        assert_eq!(
            after.config.boot_interface_selection,
            before.config.boot_interface_selection
        );
        // Require current persisted verification so learning an ID cannot schedule redundant boot
        // convergence.
        let verification = after
            .status
            .boot_interface_status_observation
            .as_ref()
            .expect("carried verification");
        assert_eq!(verification.config_version, desired.version);
        assert_eq!(verification.observed_at, observed_at);
        assert!(!verification.assumed);

        // An automatic plan preferring the retired factory MAC must preserve the explicit Pair and
        // settle without another generation.
        fixture.plan.boot_target =
            MachineBootInterfaceTarget::MacOnly(fixture.old_interface.mac_address);
        fixture.plan.boot_selection_source = BootInterfaceSelectionSource::RedfishSerialNumber;
        let admission = admin_lock_admission().await;
        let mut txn = pool.begin().await?;
        let admitted_interface_ids = lock_host_pf_initialization(
            &mut txn,
            &fixture.host_id,
            fixture.state_version,
            &[fixture.dpu_id],
            &[fixture.plan.network_primary_mac, boot_mac],
        )
        .await?
        .expect("host PF initialization admitted");
        assert!(
            !repair_host_pf_interfaces(
                &mut txn,
                &fixture.host_id,
                &fixture.plan,
                &admitted_interface_ids,
                Some(chrono::Duration::hours(1))
            )
            .await?
        );
        txn.commit().await?;
        drop(admission);

        // Reload the committed retry to prove it preserved the complete Pair and its selection
        // decision.
        let retried = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
            .await?
            .expect("host after retry");
        let retained = retried
            .config
            .desired_boot_interface
            .as_ref()
            .expect("retained Pair");
        assert_eq!(retained.value, desired.value);
        assert_eq!(retained.version, desired.version);
        assert_eq!(
            retried.config.boot_interface_selection,
            after.config.boot_interface_selection
        );
    }
    Ok(())
}

/// Reads interface-row attribution so lifecycle tests can distinguish clearing from snapshot
/// filtering.
///
/// # Arguments
///
/// - `txn`: Connection used to read the interface's stored primary-selection source and decision
///   time.
/// - `interface_id`: Physical interface row to read so snapshot filtering cannot hide retained
///   attribution.
async fn persisted_primary_selection(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> Result<Option<model::machine_boot_interface::InterfaceSelection>, sqlx::Error> {
    let (source, updated_at): (Option<BootInterfaceSelectionSource>, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT primary_selection_source, primary_selection_updated_at FROM machine_interfaces WHERE id = $1")
            .bind(interface_id)
            .fetch_one(txn)
            .await?;
    Ok(source
        .map(|source| model::machine_boot_interface::InterfaceSelection { source, updated_at }))
}

/// Clears outgoing authority on primary changes and records a fresh decision on reselection,
/// preventing an old Operator choice from returning with a reused row.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn primary_selection_reselection_cannot_restore_stale_operator_authority(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Give the initial owned primary explicit networking authority before exercising row reuse.
    let fixture = fixture(&pool).await?;
    let mut txn = pool.begin().await?;
    set_primary_interface_selection(
        &mut txn,
        &fixture.host_id,
        BootInterfaceSelectionSource::Operator,
        true,
    )
    .await?;
    let original = persisted_primary_selection(&mut txn, fixture.old_interface.id)
        .await?
        .expect("Operator decision");

    // A repeated primary and association write must preserve the original decision time.
    set_primary_interface(&fixture.old_interface.id, true, &mut txn).await?;
    associate_interface_with_machine(
        &fixture.old_interface.id,
        MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
        &mut txn,
    )
    .await?;
    assert!(
        !set_primary_interface_selection(
            &mut txn,
            &fixture.host_id,
            BootInterfaceSelectionSource::Operator,
            false
        )
        .await?
    );
    let unchanged = crate::machine::find_one(&mut *txn, &fixture.host_id, Default::default())
        .await?
        .expect("unchanged host");
    assert_eq!(unchanged.config.primary_interface_selection, Some(original));

    // Select a different owned row through the bulk setters, which must discard outgoing authority.
    let segments = load_admin_segments(&mut txn).await?;
    let replacement = create(
        &mut txn,
        &segments,
        &MacAddress::new([2, 0, 0, 0, 0x91, 8]),
        false,
        AddressSelectionStrategy::NextAvailableIp,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &replacement.id,
        MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
        &mut txn,
    )
    .await?;
    set_primary_interfaces(&[fixture.old_interface.id], false, &mut txn).await?;
    set_primary_interfaces(&[replacement.id], true, &mut txn).await?;
    set_primary_interface_selection(
        &mut txn,
        &fixture.host_id,
        BootInterfaceSelectionSource::RedfishSerialNumber,
        true,
    )
    .await?;
    assert!(
        persisted_primary_selection(&mut txn, fixture.old_interface.id)
            .await?
            .is_none()
    );

    // Reselect the former Operator row automatically after demoting the replacement.
    demote_primary_interfaces_for_machine(fixture.host_id.as_machine_id(), &mut txn).await?;
    set_primary_interface(&fixture.old_interface.id, true, &mut txn).await?;
    assert!(
        persisted_primary_selection(&mut txn, fixture.old_interface.id)
            .await?
            .is_none()
    );
    set_primary_interface_selection(
        &mut txn,
        &fixture.host_id,
        BootInterfaceSelectionSource::LegacyUnknown,
        true,
    )
    .await?;
    txn.commit().await?;

    // Reload the selected interface and the physical retired row to prove the old Operator decision
    // is gone.
    let selected = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("reselected host");
    let decision = selected
        .config
        .primary_interface_selection
        .expect("new decision");
    assert_eq!(decision.source, BootInterfaceSelectionSource::LegacyUnknown);
    assert_ne!(decision.updated_at, original.updated_at);
    assert_eq!(
        selected
            .status
            .interfaces
            .iter()
            .find(|row| row.primary_interface)
            .expect("primary")
            .id,
        fixture.old_interface.id
    );
    let mut read = pool.begin().await?;
    assert!(
        persisted_primary_selection(&mut read, replacement.id)
            .await?
            .is_none()
    );
    read.rollback().await?;
    Ok(())
}

/// Clears a prior machine's primary decision on reassignment and BMC conversion while preserving
/// idempotent associations, preventing explicit intent from following a reused interface.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn primary_selection_follows_current_machine_association(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // A second machine makes same-kind ownership reassignment observable independently of boot
    // intent.
    let fixture = fixture(&pool).await?;
    let other_host = MachineId::new(MachineIdSource::Tpm, [0x95; 32], MachineType::Host);
    let mut txn = pool.begin().await?;
    crate::machine::create(
        &mut txn,
        None,
        &other_host,
        ManagedHostState::Created,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;

    // Both association APIs preserve identical ownership but clear attribution on a real handoff.
    for (scenario, bulk) in [
        // The single-row path compares the old association inside its update.
        ("single-row machine reassignment", false),
        // The batch path must apply the same rule to every affected interface.
        ("batch machine reassignment", true),
    ] {
        // Restore the original host and its Operator decision before testing this association API.
        associate_interface_with_machine(
            &fixture.old_interface.id,
            MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
            &mut txn,
        )
        .await?;
        set_primary_interface_selection(
            &mut txn,
            &fixture.host_id,
            BootInterfaceSelectionSource::Operator,
            true,
        )
        .await?;
        let before = persisted_primary_selection(&mut txn, fixture.old_interface.id).await?;
        if bulk {
            associate_interfaces_with_machine(
                &[fixture.old_interface.id],
                fixture.host_id.as_machine_id(),
                &mut txn,
            )
            .await?;
        } else {
            associate_interface_with_machine(
                &fixture.old_interface.id,
                MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
                &mut txn,
            )
            .await?;
        }
        assert_eq!(
            persisted_primary_selection(&mut txn, fixture.old_interface.id).await?,
            before,
            "{scenario}"
        );
        if bulk {
            associate_interfaces_with_machine(&[fixture.old_interface.id], &other_host, &mut txn)
                .await?;
        } else {
            associate_interface_with_machine(
                &fixture.old_interface.id,
                MachineInterfaceAssociation::Machine(other_host),
                &mut txn,
            )
            .await?;
        }
        let reassigned = crate::machine::find_one(&mut *txn, &other_host, Default::default())
            .await?
            .expect("new owner");
        assert!(reassigned.config.primary_interface_selection.is_none());
        assert!(
            persisted_primary_selection(&mut txn, fixture.old_interface.id)
                .await?
                .is_none()
        );
    }

    // Both BMC conversion paths must discard networking attribution, even when ownership stays the
    // same.
    for (scenario, direct_type) in [
        // Type-only updates exclude BMC rows from networking-primary reads.
        ("BMC conversion through type update", true),
        // BMC association also forces the primary flag off.
        ("BMC conversion through association", false),
    ] {
        // Restore a Data primary with Operator attribution before testing this BMC conversion API.
        set_interface_type(&fixture.old_interface.id, InterfaceType::Data, &mut txn).await?;
        set_primary_interface(&fixture.old_interface.id, true, &mut txn).await?;
        set_primary_interface_selection(
            &mut txn,
            &other_host,
            BootInterfaceSelectionSource::Operator,
            true,
        )
        .await?;
        if direct_type {
            set_interface_type(&fixture.old_interface.id, InterfaceType::Bmc, &mut txn).await?;
        } else {
            associate_bmc_interface(
                &fixture.old_interface.id,
                MachineInterfaceAssociation::Machine(other_host),
                &mut txn,
            )
            .await?;
        }
        let management = crate::machine::find_one(&mut *txn, &other_host, Default::default())
            .await?
            .expect("BMC owner");
        assert!(
            management.config.primary_interface_selection.is_none(),
            "{scenario}"
        );
        assert!(
            persisted_primary_selection(&mut txn, fixture.old_interface.id)
                .await?
                .is_none()
        );
    }
    txn.rollback().await?;
    Ok(())
}

/// Finishes a remaining prediction for an already-owned primary without demoting it or changing its
/// decision, preventing idempotent DHCP bookkeeping from erasing Operator intent.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn prediction_bookkeeping_preserves_owned_primary_selection(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep a prediction alongside the same owned primary, as permitted by the promotion path.
    let fixture = fixture(&pool).await?;
    let mut setup = pool.begin().await?;
    set_primary_interface_selection(
        &mut setup,
        &fixture.host_id,
        BootInterfaceSelectionSource::Operator,
        true,
    )
    .await?;
    let before = crate::machine::find_one(&mut *setup, &fixture.host_id, Default::default())
        .await?
        .expect("owned primary");
    crate::predicted_machine_interface::create(
        NewPredictedMachineInterface {
            machine_id: &fixture.host_id,
            mac_address: fixture.old_interface.mac_address,
            expected_network_segment_type: NetworkSegmentType::Admin,
            boot_interface_id: Some("NIC.Old"),
            primary_interface: true,
        },
        &mut setup,
    )
    .await?;
    setup.commit().await?;

    // Promote under the existing segment lock so the operation only completes prediction
    // bookkeeping.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let segments = vec![fixture.old_interface.segment_id];
    lock_network_segments_exclusive(&mut txn, &segments).await?;
    let prediction = crate::predicted_machine_interface::find_by_mac_address(
        &mut *txn,
        fixture.old_interface.mac_address,
    )
    .await?
    .expect("prediction");
    move_predicted_machine_interface_to_machine(
        &mut txn,
        &prediction,
        "192.0.2.1".parse()?,
        None,
        &segments,
        true,
    )
    .await?;
    txn.commit().await?;
    drop(admission);

    // Reload both records to prove the prediction disappeared while the existing primary and
    // decision survived.
    let after = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("host after bookkeeping");
    assert_eq!(
        after.config.primary_interface_selection,
        before.config.primary_interface_selection
    );
    assert!(
        after
            .status
            .interfaces
            .iter()
            .any(|row| row.id == fixture.old_interface.id && row.primary_interface)
    );
    let mut read = pool.begin().await?;
    assert!(
        crate::predicted_machine_interface::find_by_mac_address(
            &mut *read,
            fixture.old_interface.mac_address
        )
        .await?
        .is_none()
    );
    read.rollback().await?;
    Ok(())
}

/// Restores interfaces, allocations, boot decisions and networking versions when repair fails at
/// its final network publication, preventing partial PF correction from surviving rollback.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn repair_rolls_back_mutations_when_network_publication_fails(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Set both plan sources to UEFI, distinct from the fixture's persisted serial-based decisions.
    let mut fixture = fixture(&pool).await?;
    fixture.plan.network_selection_source = BootInterfaceSelectionSource::RedfishUefiPci;
    fixture.plan.boot_selection_source = BootInterfaceSelectionSource::RedfishUefiPci;
    let query = "SELECT jsonb_build_object(
        'interfaces', (SELECT jsonb_agg(to_jsonb(i) ORDER BY i.id) FROM machine_interfaces i
            WHERE i.machine_id = $1 OR i.attached_dpu_machine_id = $2 OR i.mac_address = $3),
        'allocations', (SELECT jsonb_agg(to_jsonb(a) ORDER BY a.id) FROM machine_interface_addresses a
            JOIN machine_interfaces i ON i.id = a.interface_id WHERE i.machine_id = $1),
        'boot', (SELECT to_jsonb(b) FROM machine_boot_interfaces b WHERE b.machine_id = $1),
        'network_versions', (SELECT jsonb_agg(jsonb_build_object('id', m.id, 'network_config_version', m.network_config_version, 'version', m.version) ORDER BY m.id)
            FROM machines m WHERE m.id = $1 OR m.id = $2))";
    let before: serde_json::Value = sqlx::query_scalar(query)
        .bind(fixture.host_id)
        .bind(fixture.dpu_id)
        .bind(fixture.plan.network_primary_mac)
        .fetch_one(&pool)
        .await?;
    // The generated MachineId and ConfigVersion literals contain no SQL quotes; CHECK definitions
    // cannot use bind parameters.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE machines ADD CONSTRAINT test_reject_host_pf_network_update
        CHECK (id != '{}' OR network_config_version = '{}')",
        fixture.host_id, fixture.network_version
    )))
    .execute(&pool)
    .await?;

    // Fail inside repair after row adoption, primary/provenance changes, address transfer and
    // desired-boot publication.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let admitted_interface_ids = lock_host_pf_initialization(
        &mut txn,
        &fixture.host_id,
        fixture.state_version,
        &[fixture.dpu_id],
        &[fixture.plan.network_primary_mac],
    )
    .await?
    .expect("host PF initialization admitted");
    let error = repair_host_pf_interfaces(
        &mut txn,
        &fixture.host_id,
        &fixture.plan,
        &admitted_interface_ids,
        None,
    )
    .await
    .expect_err("reject network publication");
    let DatabaseError::Sqlx(error) = error else {
        panic!("expected database check failure");
    };
    assert_eq!(
        error
            .source
            .as_database_error()
            .and_then(|error| error.constraint()),
        Some("test_reject_host_pf_network_update")
    );
    txn.rollback().await?;
    drop(admission);

    // Reload complete persisted rows to verify both selection timestamps and versions after
    // rollback.
    let after: serde_json::Value = sqlx::query_scalar(query)
        .bind(fixture.host_id)
        .bind(fixture.dpu_id)
        .bind(fixture.plan.network_primary_mac)
        .fetch_one(&pool)
        .await?;
    assert_eq!(after, before);
    let mut read = pool.begin().await?;
    assert!(
        find_by_mac_address(&mut *read, fixture.plan.network_primary_mac)
            .await?
            .is_empty()
    );
    let host = crate::machine::find_one(&mut *read, &fixture.host_id, Default::default())
        .await?
        .expect("rolled-back host");
    assert_eq!(host.network_config.version, fixture.network_version);
    assert_eq!(
        host.config
            .primary_interface_selection
            .expect("restored source")
            .source,
        BootInterfaceSelectionSource::RedfishSerialNumber
    );
    read.rollback().await?;
    Ok(())
}

/// Retains an explicitly selected owned HostInband primary while consuming a secondary BF4 boot
/// prediction, preventing automatic bookkeeping from undoing an Operator networking choice.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn bf4_boot_prediction_preserves_explicit_owned_nic_primary(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep a remaining boot-only prediction beside an owned NIC explicitly selected for networking
    // and boot.
    let fixture = fixture(&pool).await?;
    let mut setup = pool.begin().await?;
    let mut inband = crate::test_support::network_segment::admin_segment(
        "explicit-boot-nic",
        "198.51.100.0/24",
        "198.51.100.1",
        3,
    );
    inband.segment_type = NetworkSegmentType::HostInband;
    let inband =
        crate::network_segment::persist(inband, &mut setup, NetworkSegmentControllerState::Ready)
            .await?;
    let mac = MacAddress::new([2, 0, 0, 0, 0x91, 9]);
    let nic = create(
        &mut setup,
        std::slice::from_ref(&inband),
        &mac,
        false,
        AddressSelectionStrategy::NextAvailableIp,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &nic.id,
        MachineInterfaceAssociation::Machine(fixture.host_id.to_machine_id()),
        &mut setup,
    )
    .await?;
    demote_primary_interfaces_for_machine(fixture.host_id.as_machine_id(), &mut setup).await?;
    set_primary_interface(&nic.id, true, &mut setup).await?;
    set_primary_interface_selection(
        &mut setup,
        &fixture.host_id,
        BootInterfaceSelectionSource::Operator,
        true,
    )
    .await?;
    crate::machine_desired_boot_interface::set(
        &mut setup,
        &fixture.host_id,
        &MachineBootInterfaceTarget::MacOnly(mac),
        BootInterfaceSelectionSource::Operator,
    )
    .await?;
    crate::predicted_machine_interface::create(
        NewPredictedMachineInterface {
            machine_id: &fixture.host_id,
            mac_address: mac,
            expected_network_segment_type: NetworkSegmentType::HostInband,
            boot_interface_id: Some("NIC.Embedded.1-1-1"),
            primary_interface: false,
        },
        &mut setup,
    )
    .await?;
    setup.commit().await?;
    let before = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("selected host");

    // Finish the remaining prediction under the ordinary promotion locks, retaining the actual
    // owned selection.
    let admission = admin_lock_admission().await;
    let mut txn = pool.begin().await?;
    let segments = vec![fixture.old_interface.segment_id, inband.id];
    lock_network_segments_exclusive(&mut txn, &segments).await?;
    let prediction = crate::predicted_machine_interface::find_by_mac_address(&mut *txn, mac)
        .await?
        .expect("boot prediction");
    move_predicted_machine_interface_to_machine(
        &mut txn,
        &prediction,
        "198.51.100.1".parse()?,
        None,
        &segments,
        true,
    )
    .await?;
    txn.commit().await?;
    drop(admission);

    // Reload networking, boot and prediction state so neither a demotion nor lost Operator
    // attribution can be hidden.
    let after = crate::machine::find_one(&pool, &fixture.host_id, Default::default())
        .await?
        .expect("host after bookkeeping");
    assert_eq!(
        after
            .status
            .interfaces
            .iter()
            .find(|row| row.primary_interface)
            .expect("explicit primary")
            .id,
        nic.id
    );
    assert_eq!(
        after.config.primary_interface_selection,
        before.config.primary_interface_selection
    );
    assert_eq!(
        after.config.boot_interface_selection,
        before.config.boot_interface_selection
    );
    assert_eq!(
        after
            .config
            .desired_boot_interface
            .as_ref()
            .map(|target| (&target.value, target.version)),
        before
            .config
            .desired_boot_interface
            .as_ref()
            .map(|target| (&target.value, target.version))
    );
    let mut read = pool.begin().await?;
    assert!(
        crate::predicted_machine_interface::find_by_mac_address(&mut *read, mac)
            .await?
            .is_none()
    );
    read.rollback().await?;
    Ok(())
}
