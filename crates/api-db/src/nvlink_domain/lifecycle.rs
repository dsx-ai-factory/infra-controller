/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Persistence shared by Domain ingestion and maintenance handlers.

use std::collections::BTreeMap;

use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::{RackGroupId, RackId};
use chrono::{DateTime, Utc};
use config_version::{ConfigVersion, Versioned};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::nvlink_domain::{
    NvLinkDomain, NvLinkDomainConfig, NvLinkDomainMember, NvLinkDomainSnapshot, NvLinkDomainState,
};
use model::rack::{FirmwareUpgradeJob, NvosUpdateJob};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::db_read::DbReader;
use crate::{ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult};

#[derive(sqlx::FromRow)]
struct ControllerRow {
    id: NvLinkDomainId,
    rack_group_id: RackGroupId,
    name: Option<String>,
    members: Json<Vec<NvLinkDomainMember>>,
    config: Json<NvLinkDomainConfig>,
    version: ConfigVersion,
    controller_state: Json<NvLinkDomainState>,
    controller_state_version: ConfigVersion,
    controller_state_outcome: Option<Json<PersistentStateHandlerOutcome>>,
    deleted: Option<DateTime<Utc>>,
    firmware_upgrade_jobs: Option<Json<BTreeMap<RackId, FirmwareUpgradeJob>>>,
    nvos_update_jobs: Option<Json<BTreeMap<RackId, NvosUpdateJob>>>,
}

/// Create a controller-owned Domain and initial history in the caller's transaction.
/// The caller must roll back the entire transaction on failure.
pub async fn create(
    txn: &mut PgConnection,
    domain: &NvLinkDomain,
) -> DatabaseResult<ConfigVersion> {
    create_with_config(txn, domain, &NvLinkDomainConfig::default()).await
}

/// Groups with no declaration.
pub async fn groups_without_domains(reader: impl DbReader<'_>) -> DatabaseResult<Vec<RackGroupId>> {
    let query = "SELECT g.rack_group_id FROM expected_rack_groups g
        WHERE NOT EXISTS (SELECT 1 FROM nvlink_domains d WHERE d.rack_group_id=g.rack_group_id)
        ORDER BY g.rack_group_id";
    sqlx::query_scalar(query)
        .fetch_all(reader)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Recheck ownership after obtaining the group lock shared with manual admission.
pub async fn create_default_if_missing(
    txn: &mut PgConnection,
    rack_group_id: &RackGroupId,
) -> DatabaseResult<()> {
    let query = "SELECT rack_group_id FROM expected_rack_groups WHERE rack_group_id=$1 FOR UPDATE SKIP LOCKED";
    let locked: Option<RackGroupId> = sqlx::query_scalar(query)
        .bind(rack_group_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if locked.is_none() {
        return Ok(());
    }
    let query = "SELECT EXISTS (SELECT 1 FROM nvlink_domains WHERE rack_group_id=$1)";
    if sqlx::query_scalar::<_, bool>(query)
        .bind(rack_group_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
    {
        return Ok(());
    }
    let group = crate::expected_rack_group::find_by_rack_group_id(&mut *txn, rack_group_id)
        .await?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "expected_rack_group",
            id: rack_group_id.to_string(),
        })?;
    crate::expected_rack_group::check_rack_ownership(&mut *txn, &group).await?;
    let members = model::nvlink_domain::derive_managed_members(&group)
        .map_err(DatabaseError::InvalidArgument)?;
    if members.is_empty() {
        // A group without a Compute or Switch tray stays eligible for a later pass.
        return Ok(());
    }
    let domain = NvLinkDomain {
        id: NvLinkDomainId::new(rack_group_id.as_str()),
        rack_group_id: rack_group_id.clone(),
        name: Some(group.metadata.name).filter(|name| !name.is_empty()),
        members: Vec::new(),
    };
    create_with_config(
        txn,
        &domain,
        &NvLinkDomainConfig {
            managed: true,
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

async fn create_with_config(
    txn: &mut PgConnection,
    domain: &NvLinkDomain,
    config: &NvLinkDomainConfig,
) -> DatabaseResult<ConfigVersion> {
    super::create(txn, domain).await?;
    let version = ConfigVersion::initial();
    let query = "UPDATE nvlink_domains SET controller_state=$2,
        controller_state_version=$3, version=$3, config=$4 WHERE id=$1";
    let result = sqlx::query(query)
        .bind(&domain.id)
        .bind(Json(NvLinkDomainState::Created))
        .bind(version)
        .bind(Json(config))
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if result.rows_affected() != 1 {
        return Err(DatabaseError::NotFoundError {
            kind: "nvlink_domain",
            id: domain.id.to_string(),
        });
    }
    crate::state_history::persist(
        txn,
        crate::state_history::StateHistoryTableId::NvLinkDomain,
        &domain.id,
        &NvLinkDomainState::Created,
        version,
    )
    .await?;
    Ok(version)
}

/// List adopted Domains, including deletion requests that still hold member positions.
pub async fn find_ids(reader: impl DbReader<'_>) -> DatabaseResult<Vec<NvLinkDomainId>> {
    let query = "SELECT id FROM nvlink_domains WHERE controller_state IS NOT NULL
        AND controller_state_version IS NOT NULL AND version IS NOT NULL ORDER BY id";
    sqlx::query_scalar(query)
        .fetch_all(reader)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Load declaration, member positions, and runtime fields from one database snapshot.
/// Missing or unadopted declarations return None.
pub async fn find_snapshot(
    reader: impl DbReader<'_>,
    id: &NvLinkDomainId,
) -> DatabaseResult<Option<NvLinkDomainSnapshot>> {
    let query = "SELECT d.id, d.rack_group_id, d.name, d.config, d.version,
        d.controller_state, d.controller_state_version, d.controller_state_outcome, d.deleted,
        d.firmware_upgrade_jobs, d.nvos_update_jobs,
        COALESCE((SELECT jsonb_agg(jsonb_build_object('rack_index', m.rack_index,
        'slot_index', m.slot_index, 'component_type', m.component_type)
        ORDER BY m.rack_index, m.slot_index, m.component_type)
        FROM nvlink_domain_members m WHERE m.domain_id=d.id), '[]'::jsonb) AS members
        FROM nvlink_domains d WHERE d.id=$1 AND d.controller_state IS NOT NULL
        AND d.controller_state_version IS NOT NULL AND d.version IS NOT NULL";
    let row: Option<ControllerRow> = sqlx::query_as(query)
        .bind(id)
        .fetch_optional(reader)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(row.map(|row| NvLinkDomainSnapshot {
        domain: NvLinkDomain {
            id: row.id,
            rack_group_id: row.rack_group_id,
            name: row.name,
            members: row.members.0,
        },
        config: Versioned::new(row.config.0, row.version),
        controller_state: Versioned::new(row.controller_state.0, row.controller_state_version),
        controller_state_outcome: row.controller_state_outcome.map(|outcome| outcome.0),
        deleted: row.deleted,
        firmware_upgrade_jobs: row
            .firmware_upgrade_jobs
            .map(|jobs| jobs.0)
            .unwrap_or_default(),
        nvos_update_jobs: row.nvos_update_jobs.map(|jobs| jobs.0).unwrap_or_default(),
    }))
}

/// Whether the maintenance that posted a rack-firmware device request has
/// failed, so the device must stop waiting for it: the posting Domain is
/// outside Maintenance, is being deleted, or no longer exists. A Domain posts
/// device requests only in Maintenance and leaves it only after its devices
/// finish, so a request seen outside Maintenance belongs to maintenance that
/// ended, including one from a deleted Domain whose ID was reused. Racks no longer run maintenance, so a request a
/// rack posted before upgrade fails once that rack is outside Maintenance.
pub async fn maintenance_initiator_failed<DB: crate::db_read::AsDbReader>(
    db: &mut DB,
    initiator: &str,
    rack_id: Option<&RackId>,
) -> DatabaseResult<bool> {
    if let Some(domain_id) = model::nvlink_domain::nvlink_domain_id_from_initiator(initiator) {
        return Ok(find_snapshot(db.as_db_reader(), &domain_id)
            .await?
            .is_none_or(|domain| {
                domain.deleted.is_some()
                    || !matches!(
                        domain.controller_state.value,
                        NvLinkDomainState::Maintenance { .. }
                    )
            }));
    }
    let Some(rack_id) = rack_id else {
        return Ok(false);
    };
    Ok(crate::rack::find_by(
        db.as_db_reader(),
        crate::ObjectColumnFilter::One(crate::rack::IdColumn, rack_id),
    )
    .await?
    .pop()
    .is_some_and(|rack| {
        !matches!(
            rack.controller_state.value,
            model::rack::RackState::Maintenance { .. }
        )
    }))
}

/// Devices whose pending maintenance request was posted by `initiator`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RequestedDevices {
    pub machine_ids: Vec<carbide_uuid::machine::HostMachineId>,
    pub switch_ids: Vec<carbide_uuid::switch::SwitchId>,
    pub power_shelf_ids: Vec<carbide_uuid::power_shelf::PowerShelfId>,
}

/// Finds every device, in any state, that still holds a reprovisioning request
/// posted by `initiator`, sorted by ID. Soft-deleted switches and power shelves
/// are excluded. Membership and inventory are not consulted, so ambiguous or
/// changed positions do not hide a request.
pub async fn requested_devices(
    txn: &mut PgConnection,
    initiator: &str,
) -> DatabaseResult<RequestedDevices> {
    let query = "SELECT id FROM machines
        WHERE host_reprovisioning_requested->>'initiator' = $1 ORDER BY id";
    let machine_ids = sqlx::query_scalar(query)
        .bind(initiator)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let query = "SELECT id FROM switches
        WHERE deleted IS NULL AND switch_reprovisioning_requested->>'initiator' = $1 ORDER BY id";
    let switch_ids = sqlx::query_scalar(query)
        .bind(initiator)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let query = "SELECT id FROM power_shelves
        WHERE deleted IS NULL AND power_shelf_reprovisioning_requested->>'initiator' = $1
        ORDER BY id";
    let power_shelf_ids = sqlx::query_scalar(query)
        .bind(initiator)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(RequestedDevices {
        machine_ids,
        switch_ids,
        power_shelf_ids,
    })
}

/// Lock an adopted Domain row until the caller's transaction ends.
/// Returns false when no such Domain exists.
pub async fn lock_for_update(txn: &mut PgConnection, id: &NvLinkDomainId) -> DatabaseResult<bool> {
    let query = "SELECT id FROM nvlink_domains WHERE id=$1 AND controller_state IS NOT NULL
        AND controller_state_version IS NOT NULL AND version IS NOT NULL FOR UPDATE";
    let locked: Option<NvLinkDomainId> = sqlx::query_scalar(query)
        .bind(id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(locked.is_some())
}

/// Lock the Domain after a step called a backend, so the step can record what
/// the backend accepted. Only a controller state change invalidates the
/// iteration: a configuration change made meanwhile, such as a termination
/// request, is handled on the next iteration and must not lose the record.
pub async fn lock_controller_state(
    txn: &mut PgConnection,
    snapshot: &NvLinkDomainSnapshot,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let query = "SELECT id FROM nvlink_domains WHERE id=$1 AND controller_state_version=$2
        FOR UPDATE";
    let id: Option<NvLinkDomainId> = sqlx::query_scalar(query)
        .bind(&snapshot.domain.id)
        .bind(snapshot.controller_state.version)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(if id.is_some() {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    })
}

/// Lock a current snapshot until the iteration's state, history, and outcome commit.
/// Configuration or state changes invalidate the entire iteration.
pub async fn lock_snapshot(
    txn: &mut PgConnection,
    snapshot: &NvLinkDomainSnapshot,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let query = "SELECT id FROM nvlink_domains WHERE id=$1 AND version=$2
        AND controller_state_version=$3 FOR UPDATE";
    let id: Option<NvLinkDomainId> = sqlx::query_scalar(query)
        .bind(&snapshot.domain.id)
        .bind(snapshot.config.version)
        .bind(snapshot.controller_state.version)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(if id.is_some() {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    })
}

/// Apply a state transition only at the expected controller version.
/// A deletion request prevents transitions other than Deleting.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    old_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &NvLinkDomainState,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let query = "UPDATE nvlink_domains SET controller_state=$4, controller_state_version=$3
        WHERE id=$1 AND controller_state_version=$2
        AND (deleted IS NULL OR $5)";
    let result = sqlx::query(query)
        .bind(id)
        .bind(old_version)
        .bind(new_version)
        .bind(Json(new_state))
        .bind(matches!(new_state, NvLinkDomainState::Deleting))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(if result.rows_affected() == 1 {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(ControllerStateNotCurrent)
    })
}

/// Save the last iteration's result in the caller's transaction.
pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    outcome: PersistentStateHandlerOutcome,
) -> DatabaseResult<()> {
    let query = "UPDATE nvlink_domains SET controller_state_outcome=$2 WHERE id=$1";
    let result = sqlx::query(query)
        .bind(id)
        .bind(Json(outcome))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if result.rows_affected() != 1 {
        return Err(DatabaseError::NotFoundError {
            kind: "nvlink_domain",
            id: id.to_string(),
        });
    }
    Ok(())
}

/// Replace the Domain's requests on behalf of an API caller and advance the
/// configuration version, so an in-flight controller iteration that loaded
/// the older configuration cannot persist over it. The caller holds the row
/// lock from [`lock_for_update`].
pub async fn request_config(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    current_version: ConfigVersion,
    config: &NvLinkDomainConfig,
) -> DatabaseResult<()> {
    let query = "UPDATE nvlink_domains SET config=$2, version=$3 WHERE id=$1 AND version=$4";
    let result = sqlx::query(query)
        .bind(id)
        .bind(Json(config))
        .bind(current_version.increment())
        .bind(current_version)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if result.rows_affected() != 1 {
        return Err(DatabaseError::ConcurrentModificationError(
            "nvlink_domain",
            current_version.to_string(),
        ));
    }
    Ok(())
}

/// Replace the Domain's persisted requests in the caller's transaction.
/// The caller holds the snapshot lock, so the configuration version is kept.
pub async fn update_config(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    config: &NvLinkDomainConfig,
) -> DatabaseResult<()> {
    let query = "UPDATE nvlink_domains SET config=$2 WHERE id=$1";
    update_column(txn, id, query, Some(Json(config))).await
}

/// Replace the Domain's per-rack firmware jobs in the caller's transaction.
/// An empty map clears them.
pub async fn update_firmware_upgrade_jobs(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    jobs: &BTreeMap<RackId, FirmwareUpgradeJob>,
) -> DatabaseResult<()> {
    let query = "UPDATE nvlink_domains SET firmware_upgrade_jobs=$2 WHERE id=$1";
    update_column(txn, id, query, (!jobs.is_empty()).then_some(Json(jobs))).await
}

/// Replace the Domain's per-rack NVOS jobs in the caller's transaction.
/// An empty map clears them.
pub async fn update_nvos_update_jobs(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    jobs: &BTreeMap<RackId, NvosUpdateJob>,
) -> DatabaseResult<()> {
    let query = "UPDATE nvlink_domains SET nvos_update_jobs=$2 WHERE id=$1";
    update_column(txn, id, query, (!jobs.is_empty()).then_some(Json(jobs))).await
}

async fn update_column<T: serde::Serialize + Send + Sync>(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
    query: &'static str,
    jobs: Option<Json<T>>,
) -> DatabaseResult<()> {
    let result = sqlx::query(query)
        .bind(id)
        .bind(jobs)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if result.rows_affected() != 1 {
        return Err(DatabaseError::NotFoundError {
            kind: "nvlink_domain",
            id: id.to_string(),
        });
    }
    Ok(())
}

/// Delete a Domain and release its positions only after deletion is requested and hardware work is known not to have started.
pub async fn delete_pre_hardware(
    txn: &mut PgConnection,
    id: &NvLinkDomainId,
) -> DatabaseResult<bool> {
    let query = "DELETE FROM nvlink_domains WHERE id=$1 AND deleted IS NOT NULL
        AND controller_state IN ($2, $3)";
    let result = sqlx::query(query)
        .bind(id)
        .bind(Json(NvLinkDomainState::Created))
        .bind(Json(NvLinkDomainState::Discovering))
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(result.rows_affected() != 0)
}

/// Removes a Domain marked for deletion together with its members, releasing
/// its rack group. Device requests it posted then see their initiator gone.
pub async fn delete_marked(txn: &mut PgConnection, id: &NvLinkDomainId) -> DatabaseResult<bool> {
    let query = "DELETE FROM nvlink_domains WHERE id=$1 AND deleted IS NOT NULL";
    let result = sqlx::query(query)
        .bind(id)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(result.rows_affected() != 0)
}

#[cfg(test)]
mod tests;
