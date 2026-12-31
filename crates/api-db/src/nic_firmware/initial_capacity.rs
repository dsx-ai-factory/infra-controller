// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Check the shared host update limit before starting an initial NIC flash.

use std::collections::HashSet;

use carbide_uuid::machine::{HostMachineId, MachineType};
use const_format::concatcp;
use model::machine_update_module::{
    AUTOMATIC_HOST_REPROVISION_INITIATOR, AutomaticFirmwareUpdateReference,
};

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

// An enrolled allocation reaches Failed only after lockdown readback. JSONB
// containment with [] matches any saved current_cards array.
const SETTLED_TENANT_HANDOFF: &str = r#"'{"state":"nicfirmwareupdating","operation":{"purpose":{"Allocation":{"current_cards":[]}},"phase":{"Failed":{}}}}'"#;

/// A manager-admitted reprovision keeps its slot while the tenant handoff
/// is parked in Failed so it can resume on release. Only unstarted manual
/// requests stop counting while parked. A started request always counts.
pub(crate) const HOST_REPROVISION_RESERVES_SLOT: &str = concatcp!(
    "m.host_reprovisioning_requested IS NOT NULL AND (
        m.host_reprovisioning_requested->>'started_at' IS NOT NULL OR
        m.host_reprovisioning_requested->>'initiator' = '",
    AUTOMATIC_HOST_REPROVISION_INITIATOR,
    "' OR
        (m.controller_state @> ",
    SETTLED_TENANT_HANDOFF,
    ") IS NOT TRUE)"
);

/// Compare the site's effective host limit with the manager's recorded updates
/// and live reservations, after taking the candidate's hardware and artifact locks.
/// The manager serializes starts; an unstarted host or attached-DPU reprovision
/// waits until initial or tenant firmware preparation finishes and can lend its slot to the same host.
/// DPU requests count only for automatic updates while their manager is enabled.
/// The caller retains the manager lease and candidate locks through saving the
/// operation; this query neither takes those locks nor reserves a slot itself.
/// New reservations require a positive, available limit. A reserved idle host
/// keeps its slot through NIC verification and rediscovery, including another
/// required flash after a limit reduction. Runnable work on that host still blocks it.
///
/// # Arguments
/// * `db` - Admission transaction holding the manager lease and candidate locks.
/// * `candidate` - Host that may start or continue a reserved maintenance window.
/// * `limit` - Effective site-wide maximum number of updating hosts.
/// * `updating_hosts` - Occupied hosts collected by this manager iteration.
/// * `count_dpu_reprovisions` - Whether this site's enabled DPU updater reserves capacity.
pub async fn has_slot(
    db: impl DbReader<'_>,
    candidate: HostMachineId,
    limit: i32,
    updating_hosts: &HashSet<HostMachineId>,
    count_dpu_reprovisions: bool,
) -> DatabaseResult<bool> {
    let query = concatcp!(
        r#"
        WITH requests(host_id, started) AS (
            SELECT m.id, m.host_reprovisioning_requested->>'started_at' IS NOT NULL
              FROM machines m WHERE "#,
        HOST_REPROVISION_RESERVES_SLOT,
        r#"
            UNION ALL
            SELECT i.machine_id, d.reprovisioning_requested->>'started_at' IS NOT NULL
              FROM machines d JOIN machine_interfaces i ON i.attached_dpu_machine_id = d.id
             WHERE d.reprovisioning_requested IS NOT NULL AND i.interface_type != 'Bmc'
               AND i.machine_id != d.id
               AND $3 AND d.reprovisioning_requested->>'initiator' LIKE $4
            UNION ALL
            SELECT id, true FROM machines WHERE controller_state->>'state' = 'nicfirmwareupdating'
               AND NOT controller_state @> "#,
        SETTLED_TENANT_HANDOFF,
        r#"
            UNION ALL
            SELECT id, false FROM machines
             WHERE nic_firmware_baseline->'idle_update'->>'state' = 'started'
        )
        SELECT r.host_id, bool_or(r.started) OR (
                   h.controller_state @> '{"state":"hostinit","machine_state":{"state":"checkingnicfirmware"}}'
                   OR h.controller_state @> '{"state":"assigned","instance_state":{"state":"checkingnicfirmware"}}'
               ) IS NOT TRUE,
               COALESCE(h.nic_firmware_baseline->'idle_update'->>'state' = 'started', false)
          FROM requests r JOIN machines h ON h.id = r.host_id
         WHERE h.id LIKE $1 OR h.id LIKE $2
         GROUP BY r.host_id, h.id
    "#
    );
    let reservations: Vec<(HostMachineId, bool, bool)> = sqlx::query_as(query)
        .bind(format!("{}%", MachineType::Host.id_prefix()))
        .bind(format!("{}%", MachineType::PredictedHost.id_prefix()))
        .bind(count_dpu_reprovisions)
        .bind(format!("{}%", AutomaticFirmwareUpdateReference::REF_NAME))
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    let own = reservations.iter().find(|(host, _, _)| *host == candidate);
    if own.is_some_and(|(_, runnable, _)| *runnable)
        || (own.is_none() && updating_hosts.contains(&candidate))
    {
        return Ok(false);
    }
    // Continuing this window does not add an occupied host. Requiring a free
    // slot here can deadlock existing windows after a limit reduction.
    if own.is_some_and(|(_, _, continuing)| *continuing) {
        return Ok(true);
    }
    if limit <= 0 {
        return Ok(false);
    }
    let mut occupied = updating_hosts.clone();
    for (host, runnable, continuing) in &reservations {
        // Requests on another Checking host cannot run until that host leaves
        // preparation. Unreserved candidates still yield to every queued host.
        // A continuing window on another host is already occupied, even while
        // its NIC operation has finished and rediscovery is waiting for fresh inventory.
        if own.is_some() && !runnable && !continuing {
            occupied.remove(host);
        } else {
            occupied.insert(*host);
        }
    }
    Ok(occupied.len() < limit as usize)
}

#[cfg(test)]
mod tests {
    use carbide_uuid::instance::InstanceId;
    use carbide_uuid::machine::{MachineId, MachineIdSource};
    use model::machine::nic_firmware::initial::NicFirmwarePreparation;
    use model::machine::{InstanceState, MachineState, ManagedHostState};
    use model::test_support::machine_snapshot;

    use super::*;
    use crate::TransactionVending as _;
    /// The live check must use the scheduler's DPU policy and count each physical
    /// host once. Dormant requests can lend their slot to that host's NIC check.
    #[crate::sqlx_test]
    async fn rechecks_scheduler_capacity_on_distinct_hosts(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let candidate: HostMachineId = machine_snapshot::host_machine_id().into();
        let peer: HostMachineId =
            MachineId::new(MachineIdSource::Tpm, [128; 32], MachineType::Host).try_into()?;
        let dpu = machine_snapshot::dpu_machine_id(0);
        let preparation = NicFirmwarePreparation::awaiting_inventory(chrono::Utc::now());
        let mut setup = pool.txn_begin().await?;
        for (id, checking) in [
            (
                candidate,
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware {
                        preparation: preparation.clone(),
                    },
                },
            ),
            (
                peer,
                ManagedHostState::Assigned {
                    instance_state: InstanceState::CheckingNicFirmware {
                        instance_id: InstanceId::new(),
                        preparation,
                    },
                },
            ),
        ] {
            crate::machine::create(
                &mut setup,
                None,
                &id.into(),
                checking,
                None,
                model::machine::CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
        }
        crate::machine::create(
            &mut setup,
            None,
            &dpu.into(),
            // A DPU copy of a controller state does not independently reserve a host.
            ManagedHostState::NicFirmwareUpdating {
                operation: model::test_support::nic_firmware::operation(),
            },
            None,
            model::machine::CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        sqlx::query(
            "WITH s AS (INSERT INTO network_segments (name, version)
                          VALUES ('nic-capacity', 'V1-T0') RETURNING id)
             INSERT INTO machine_interfaces (machine_id, attached_dpu_machine_id, association_type,
                         segment_id, mac_address, primary_interface, hostname, interface_type)
                  SELECT $1,$2,'Machine',id,'02:00:00:00:00:80'::macaddr,false,'nic-capacity','Data' FROM s",
        )
        .bind(peer)
        .bind(dpu)
        .execute(&mut *setup)
        .await?;
        setup.commit().await?;

        let initially_updating = HashSet::new();
        let mut pass = pool.txn_begin().await?;
        assert!(has_slot(&mut pass, candidate, 1, &initially_updating, true).await?);
        let mut writer = pool.txn_begin().await?;
        crate::machine::trigger_dpu_reprovisioning_request(&dpu, &mut writer, "operator", true)
            .await?;
        writer.commit().await?;
        // A manual request alone does not consume the automatic update budget.
        assert!(has_slot(&mut pass, candidate, 1, &initially_updating, true).await?);

        let automatic = model::machine_update_module::DpuReprovisionInitiator::Automatic(
            AutomaticFirmwareUpdateReference {
                from: "old".into(),
                to: "new".into(),
            },
        )
        .to_string();
        let mut writer = pool.txn_begin().await?;
        crate::machine::trigger_dpu_reprovisioning_request(&dpu, &mut writer, &automatic, true)
            .await?;
        writer.commit().await?;
        // A committed automatic request is visible to the existing pass, but only
        // participates in capacity while the DPU update manager is enabled.
        for (scenario, enabled, expected) in [
            ("automatic DPU updates enabled", true, false),
            ("automatic DPU updates disabled", false, true),
        ] {
            assert_eq!(
                has_slot(&mut pass, candidate, 1, &initially_updating, enabled).await?,
                expected,
                "{scenario}"
            );
        }

        let mut writer = pool.txn_begin().await?;
        for id in [candidate, peer] {
            assert!(
                crate::host_machine_update::try_trigger_host_reprovisioning_request(
                    &mut writer,
                    "operator",
                    &id
                )
                .await?
            );
        }
        writer.commit().await?;
        let previously_reserved = HashSet::from([candidate, peer]);
        assert!(!has_slot(&mut pass, candidate, 0, &previously_reserved, true).await?);
        // Neither reprovision can start on the assigned peer until tenant preparation finishes.
        // Each checking host can use its own reservation at a site limit of one.
        assert!(has_slot(&mut pass, candidate, 1, &previously_reserved, true).await?);
        assert!(has_slot(&mut pass, peer, 1, &previously_reserved, true).await?);
        let mut writer = pool.txn_begin().await?;
        crate::machine::update_dpu_reprovision_start_time(&dpu, &mut writer).await?;
        writer.commit().await?;
        // An actual DPU start on the peer consumes one physical slot, blocks its
        // own NIC, and does not double-charge its host and DPU requests.
        assert!(!has_slot(&mut pass, candidate, 1, &previously_reserved, true).await?);
        assert!(has_slot(&mut pass, candidate, 2, &previously_reserved, true).await?);
        assert!(!has_slot(&mut pass, peer, 2, &previously_reserved, true).await?);
        pass.commit().await?;
        Ok(())
    }

    /// A completed flash still reserves its host during rediscovery. The same
    /// host can reuse its slot for a required retry, but cannot lend it to peers.
    #[crate::sqlx_test]
    async fn idle_update_retains_one_slot_through_rediscovery(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;

        let host: HostMachineId = machine_snapshot::host_machine_id().into();
        let peer: HostMachineId =
            MachineId::new(MachineIdSource::Tpm, [129; 32], MachineType::Host).try_into()?;
        let waiting: HostMachineId =
            MachineId::new(MachineIdSource::Tpm, [130; 32], MachineType::Host).try_into()?;
        let now = chrono::Utc::now();
        let checking = ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware {
                preparation: NicFirmwarePreparation::awaiting_inventory(now),
            },
        };
        let mut txn = pool.txn_begin().await?;
        for id in [host, peer, waiting] {
            crate::machine::create(
                &mut txn,
                None,
                &id.into(),
                checking.clone(),
                None,
                model::machine::CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
        }
        crate::nic_firmware::baseline::update(&mut txn, host, |baseline| {
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        })
        .await?;
        txn.commit().await?;

        let occupied = crate::nic_firmware::idle::in_progress(&pool).await?;
        assert_eq!(occupied, HashSet::from([host]));
        assert!(has_slot(&pool, host, 1, &occupied, true).await?);
        assert!(!has_slot(&pool, peer, 1, &occupied, true).await?);
        // A peer's dormant manual reservation cannot borrow an occupied window.
        let mut txn = pool.txn_begin().await?;
        assert!(
            crate::host_machine_update::try_trigger_host_reprovisioning_request(
                &mut txn, "operator", &peer,
            )
            .await?
        );
        txn.commit().await?;
        assert!(!has_slot(&pool, peer, 1, &occupied, true).await?);

        // A lowered limit must not make two already-reserved windows wait for
        // each other. Their continuation adds no host, while new work stays out.
        let mut txn = pool.txn_begin().await?;
        crate::nic_firmware::baseline::update(&mut txn, peer, |baseline| {
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        })
        .await?;
        txn.commit().await?;
        let occupied = crate::nic_firmware::idle::in_progress(&pool).await?;
        assert_eq!(occupied, HashSet::from([host, peer]));
        for (scenario, limit) in [
            // Both existing owners must drain even though their count exceeds the limit.
            ("limit below occupancy", 1),
            // Closing new capacity must not pause maintenance that already holds a slot.
            ("zero capacity", 0),
        ] {
            assert!(
                has_slot(&pool, host, limit, &occupied, true).await?,
                "{scenario}: first owner"
            );
            assert!(
                has_slot(&pool, peer, limit, &occupied, true).await?,
                "{scenario}: second owner"
            );
            assert!(
                !has_slot(&pool, waiting, limit, &occupied, true).await?,
                "{scenario}: unreserved host"
            );
        }

        // A retained slot never authorizes overlap with runnable work on its host.
        let mut txn = pool.txn_begin().await?;
        crate::machine::update_host_reprovision_start_time(&peer, &mut txn).await?;
        txn.commit().await?;
        assert!(!has_slot(&pool, peer, 0, &occupied, true).await?);

        let mut txn = pool.txn_begin().await?;
        for id in [host, peer] {
            crate::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.idle_update = None;
            })
            .await?;
        }
        crate::host_machine_update::clear_host_reprovisioning_request(&mut txn, &peer).await?;
        txn.commit().await?;
        let occupied = crate::nic_firmware::idle::in_progress(&pool).await?;
        assert!(occupied.is_empty());
        assert!(has_slot(&pool, peer, 1, &occupied, true).await?);
        Ok(())
    }
}
