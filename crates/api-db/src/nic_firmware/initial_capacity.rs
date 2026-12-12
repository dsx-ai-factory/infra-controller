// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Check the shared host update limit before starting an initial NIC flash.

use std::collections::HashSet;

use carbide_uuid::machine::{HostMachineId, MachineType};
use model::machine_update_module::AutomaticFirmwareUpdateReference;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Compare the site's effective host limit with the manager's recorded updates
/// and live reservations, after taking the candidate's hardware and artifact locks.
/// The manager serializes starts; an unstarted host or attached-DPU reprovision
/// waits until initial preparation finishes and can lend its slot to the same host.
/// DPU requests count only for automatic updates while their manager is enabled.
/// The caller retains the manager lease and candidate locks through saving the
/// operation; this query neither takes those locks nor reserves a slot itself.
/// Returns `false` for a nonpositive or exhausted limit, or when the candidate
/// already has runnable work counted against that limit.
pub async fn has_slot(
    db: impl DbReader<'_>,
    candidate: HostMachineId,
    limit: i32,
    updating_hosts: &HashSet<HostMachineId>,
    count_dpu_reprovisions: bool,
) -> DatabaseResult<bool> {
    if limit <= 0 {
        return Ok(false);
    }
    let query = r#"
        WITH requests(host_id, started) AS (
            SELECT id, host_reprovisioning_requested->>'started_at' IS NOT NULL
              FROM machines WHERE host_reprovisioning_requested IS NOT NULL
            UNION ALL
            SELECT i.machine_id, d.reprovisioning_requested->>'started_at' IS NOT NULL
              FROM machines d JOIN machine_interfaces i ON i.attached_dpu_machine_id = d.id
             WHERE d.reprovisioning_requested IS NOT NULL AND i.interface_type != 'Bmc'
               AND i.machine_id != d.id
               AND $3 AND d.reprovisioning_requested->>'initiator' LIKE $4
            UNION ALL
            SELECT id, true FROM machines WHERE controller_state->>'state' = 'nicfirmwareupdating'
        )
        SELECT r.host_id, bool_or(r.started) OR
               (h.controller_state @> '{"state":"hostinit","machine_state":{"state":"checkingnicfirmware"}}') IS NOT TRUE
          FROM requests r JOIN machines h ON h.id = r.host_id
         WHERE h.id LIKE $1 OR h.id LIKE $2
         GROUP BY r.host_id, h.id
    "#;
    let reservations: Vec<(HostMachineId, bool)> = sqlx::query_as(query)
        .bind(format!("{}%", MachineType::Host.id_prefix()))
        .bind(format!("{}%", MachineType::PredictedHost.id_prefix()))
        .bind(count_dpu_reprovisions)
        .bind(format!("{}%", AutomaticFirmwareUpdateReference::REF_NAME))
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    let own = reservations.iter().find(|(host, _)| *host == candidate);
    if own.is_some_and(|(_, runnable)| *runnable)
        || (own.is_none() && updating_hosts.contains(&candidate))
    {
        return Ok(false);
    }
    let mut occupied = updating_hosts.clone();
    for (host, runnable) in &reservations {
        // Requests on another Checking host cannot run until that host leaves
        // preparation. Unreserved candidates still yield to every queued host.
        if own.is_some() && !runnable {
            occupied.remove(host);
        } else {
            occupied.insert(*host);
        }
    }
    Ok(occupied.len() < limit as usize)
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource};
    use model::machine::nic_firmware::initial::NicFirmwarePreparation;
    use model::machine::{MachineState, ManagedHostState};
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
        let checking = ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware {
                preparation: NicFirmwarePreparation {
                    requested_at: chrono::Utc::now(),
                    targets: Vec::new(),
                    observed_dispatch: None,
                    diagnostic: None,
                    retry_inventory_after: None,
                    preflight_inventory_received_at: None,
                },
            },
        };
        let mut setup = pool.txn_begin().await?;
        for id in [candidate, peer] {
            crate::machine::create(
                &mut setup,
                None,
                &id.into(),
                checking.clone(),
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
        // Both reprovisions on the checking peer are dormant; the candidate can
        // use its own host reservation first.
        assert!(has_slot(&mut pass, candidate, 1, &previously_reserved, true).await?);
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
}
