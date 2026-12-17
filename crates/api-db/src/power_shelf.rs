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

use carbide_uuid::device::DeviceId;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::RackProfileId;
use chrono::prelude::*;
use config_version::{ConfigVersion, Versioned};
use health_report::{HealthReport, HealthReportApplyMode};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::firmware_baseline::FirmwareBaselineScope;
use model::metadata::Metadata;
use model::power_shelf::{
    NewPowerShelf, PowerShelf, PowerShelfControllerState, PowerShelfMaintenanceOperation,
    PowerShelfMaintenanceRequest, PowerShelfRackReprovisioningSkip, PowerShelfReprovisionRequest,
};
use model::rack::{MaintenanceActivity, RackFirmwareUpgradeStatus};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{
    ColumnInfo, ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult,
    FilterableQueryBuilder, ObjectColumnFilter,
};

#[cfg(test)]
mod test_explicit_columns;
#[cfg(test)]
mod test_metadata;

#[derive(Debug, Clone, Default)]
pub struct PowerShelfSearchConfig {
    // pub include_history: bool, // unused
    pub controller_state: Option<String>,
    pub rack_id: Option<String>,
}

#[derive(Copy, Clone)]
pub struct IdColumn;
impl ColumnInfo<'_> for IdColumn {
    type TableType = PowerShelf;
    type ColumnType = PowerShelfId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Copy, Clone)]
pub struct NameColumn;
impl ColumnInfo<'_> for NameColumn {
    type TableType = PowerShelf;
    type ColumnType = String;

    fn column_name(&self) -> &'static str {
        "name"
    }
}

#[derive(Copy, Clone)]
pub struct BmcMacAddressColumn;
impl ColumnInfo<'_> for BmcMacAddressColumn {
    type TableType = PowerShelf;
    type ColumnType = mac_address::MacAddress;

    fn column_name(&self) -> &'static str {
        "bmc_mac_address"
    }
}

pub async fn create(
    txn: &mut PgConnection,
    new_power_shelf: &NewPowerShelf,
) -> Result<PowerShelf, DatabaseError> {
    let state = PowerShelfControllerState::Initializing;
    let controller_state_version = ConfigVersion::initial();
    let version = ConfigVersion::initial();

    let default_metadata = Metadata::default();
    let expected_metadata = new_power_shelf
        .metadata
        .as_ref()
        .unwrap_or(&default_metadata);
    let metadata_name = match expected_metadata.name.as_str() {
        "" => new_power_shelf.id.to_string(),
        name => name.to_string(),
    };
    let metadata = Metadata {
        name: metadata_name,
        description: expected_metadata.description.clone(),
        labels: expected_metadata.labels.clone(),
    };

    let query = sqlx::query_as::<_, PowerShelfId>(
        "INSERT INTO power_shelves (id, name, config, controller_state, controller_state_version, bmc_mac_address, description, labels, version, rack_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
    );
    let _: PowerShelfId = query
        .bind(new_power_shelf.id)
        .bind(&metadata.name)
        .bind(sqlx::types::Json(&new_power_shelf.config))
        .bind(sqlx::types::Json(&state))
        .bind(controller_state_version)
        .bind(new_power_shelf.bmc_mac_address)
        .bind(&metadata.description)
        .bind(sqlx::types::Json(&metadata.labels))
        .bind(version)
        .bind(&new_power_shelf.rack_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new("create power_shelf", e))?;

    Ok(PowerShelf {
        id: new_power_shelf.id,
        config: new_power_shelf.config.clone(),
        status: None,
        deleted: None,
        bmc_mac_address: new_power_shelf.bmc_mac_address,
        bmc_credential_rotation_requested: false,
        decommission_requested: false,
        bmc_info: None,
        controller_state: Versioned {
            value: state,
            version: controller_state_version,
        },
        controller_state_outcome: None,
        metadata,
        version,
        rack_id: new_power_shelf.rack_id.clone(),
        nvlink_domain_uuid: None,
        power_shelf_maintenance_requested: None,
        power_shelf_reprovisioning_requested: None,
        firmware_upgrade_status: None,
        rack_firmware_reprovisioning_skip: None,
        health_reports: Default::default(),
    })
}

pub async fn find_by_name(
    conn: impl DbReader<'_>,
    name: &str,
) -> DatabaseResult<Option<PowerShelf>> {
    let mut power_shelves =
        find_by(conn, ObjectColumnFilter::One(NameColumn, &name.to_string())).await?;

    if power_shelves.is_empty() {
        Ok(None)
    } else if power_shelves.len() == 1 {
        Ok(Some(power_shelves.swap_remove(0)))
    } else {
        Err(DatabaseError::new(
            "PowerShelf::find_by_name",
            sqlx::Error::Decode(
                eyre::eyre!(
                    "searching for PowerShelf {} returned multiple results",
                    name
                )
                .into(),
            ),
        ))
    }
}

/// Lock one active power shelf until the caller's transaction completes.
pub async fn lock_for_update(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
) -> DatabaseResult<bool> {
    let query = "SELECT id FROM power_shelves WHERE id = $1 AND deleted IS NULL FOR UPDATE";
    sqlx::query_as::<_, (PowerShelfId,)>(query)
        .bind(power_shelf_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))
        .map(|row| row.is_some())
}

pub async fn find_by_id(
    conn: impl DbReader<'_>,
    id: &PowerShelfId,
) -> DatabaseResult<Option<PowerShelf>> {
    let mut power_shelves = find_by(conn, ObjectColumnFilter::One(IdColumn, id)).await?;

    if power_shelves.is_empty() {
        Ok(None)
    } else if power_shelves.len() == 1 {
        Ok(Some(power_shelves.swap_remove(0)))
    } else {
        Err(DatabaseError::new(
            "PowerShelf::find_by_id",
            sqlx::Error::Decode(
                eyre::eyre!("searching for PowerShelf {} returned multiple results", id).into(),
            ),
        ))
    }
}

// TODO(chet): Per Issue #925, the goal is to link machines to BMCs via
// the machine_interfaces table, but for now this is going to be like
// this until I take care of the issue.
pub async fn find_by_bmc_mac_address(
    conn: impl DbReader<'_>,
    bmc_mac_address: mac_address::MacAddress,
) -> DatabaseResult<Option<PowerShelf>> {
    let power_shelves = find_by(
        conn,
        ObjectColumnFilter::One(BmcMacAddressColumn, &bmc_mac_address),
    )
    .await?;
    Ok(power_shelves.into_iter().next())
}

/// BMC MAC address and configured name of every power shelf record, deleted
/// ones included, so the result matches the per-shelf lookups for each value.
pub async fn find_all_bmc_mac_addresses_and_names(
    txn: impl DbReader<'_>,
) -> DatabaseResult<Vec<(Option<mac_address::MacAddress>, String)>> {
    let query = "SELECT bmc_mac_address, COALESCE(config->>'name', name) FROM power_shelves";
    sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("power_shelf::find_all_bmc_mac_addresses_and_names", e))
}

pub async fn find_ids(
    txn: impl DbReader<'_>,
    filter: model::power_shelf::PowerShelfSearchFilter,
) -> Result<Vec<PowerShelfId>, DatabaseError> {
    let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT ps.id FROM power_shelves ps");

    if filter.bmc_mac.is_some() {
        qb.push(" JOIN machine_interfaces mi ON mi.power_shelf_id = ps.id");
    }

    qb.push(" WHERE TRUE");

    if let Some(rack_id) = filter.rack_id {
        qb.push(" AND ps.rack_id = ");
        qb.push_bind(rack_id);
    }
    match filter.deleted {
        model::DeletedFilter::Exclude => qb.push(" AND ps.deleted IS NULL"),
        model::DeletedFilter::Only => qb.push(" AND ps.deleted IS NOT NULL"),
        model::DeletedFilter::Include => &mut qb,
    };

    if let Some(state) = &filter.controller_state {
        qb.push(" AND ps.controller_state->>'state' = ");
        qb.push_bind(state);
    }

    if let Some(mac) = filter.bmc_mac {
        qb.push(" AND mi.mac_address = ");
        qb.push_bind(mac);
    }

    qb.build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("power_shelf::find_ids", e))
}

/// Base relation for loading power shelves. Wraps the `power_shelves` table in a
/// derived table (aliased `power_shelves`) that adds a `bmc_info` JSON column
/// resolved from the `Bmc` machine_interface linked back to the shelf --
/// mirroring how the machine snapshot query materializes `bmc_info` (see
/// `sql/machine_snapshots.sql.template`). Keeping the alias `power_shelves` lets
/// the generic `FilterableQueryBuilder` filters reference unqualified columns.
const POWER_SHELVES_WITH_BMC_INFO: &str = r#"SELECT
    id, config, status, deleted, bmc_mac_address, bmc_info,
    bmc_credential_rotation_requested, decommission_requested,
    controller_state, controller_state_version, controller_state_outcome,
    power_shelf_maintenance_requested || jsonb_build_object('action_id', (SELECT id FROM cm_actions WHERE power_shelf_id = power_shelves.id AND request_key = power_shelves.power_shelf_maintenance_requested->>'requested_at')) AS power_shelf_maintenance_requested, power_shelf_reprovisioning_requested,
    firmware_upgrade_status, rack_firmware_reprovisioning_skip, nvlink_domain_uuid,
    name, description, labels, version, rack_id, health_reports
FROM (
    SELECT ps.*, bmc.json AS bmc_info
    FROM power_shelves ps
    LEFT JOIN LATERAL (
        SELECT jsonb_strip_nulls(jsonb_build_object(
            'machine_interface_id', bmc_i.id,
            'ip', host(bmc_addr.address),
            'mac', bmc_i.mac_address::text
        )) AS json
        FROM machine_interfaces bmc_i
        LEFT JOIN LATERAL (
            SELECT a.address
            FROM machine_interface_addresses a
            WHERE a.interface_id = bmc_i.id
            ORDER BY family(a.address), a.address
            LIMIT 1
        ) AS bmc_addr ON true
        WHERE bmc_i.power_shelf_id = ps.id
          AND bmc_i.interface_type = 'Bmc'
        ORDER BY bmc_i.created ASC
        LIMIT 1
    ) AS bmc ON true
) AS power_shelves"#;

pub async fn find_by<'a, C: ColumnInfo<'a, TableType = PowerShelf>>(
    conn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> DatabaseResult<Vec<PowerShelf>> {
    let mut query = FilterableQueryBuilder::new(POWER_SHELVES_WITH_BMC_INFO).filter(&filter);

    query
        .build_query_as()
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(query.sql(), e))
}

/// `try_update_controller_state` writes the power shelf state and `new_version`
/// when the version matches `expected_version`.
///
/// A missing shelf, changed version, or stale maintenance admission returns
/// `NotApplied(ControllerStateNotCurrent)`. An already-admitted request can save
/// its progress even when the pending request has been replaced or cleared.
/// `Applied(())` leaves the write in the caller's transaction; database failures
/// remain errors.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    expected_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &PowerShelfControllerState,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let maintenance_request = match new_state {
        PowerShelfControllerState::Maintenance { request, .. } => request.as_ref(),
        _ => None,
    };
    let query_result = sqlx::query_as::<_, PowerShelfId>(
            "UPDATE power_shelves SET controller_state = $1, controller_state_version = $2 WHERE id = $3 AND controller_state_version = $4 AND ($5::jsonb IS NULL OR power_shelf_maintenance_requested = $5::jsonb - 'action_id' OR (controller_state->>'state' = 'maintenance' AND controller_state->'request' = $5::jsonb)) RETURNING id",
        )
            .bind(sqlx::types::Json(new_state))
            .bind(new_version)
            .bind(power_shelf_id)
            .bind(expected_version)
            .bind(maintenance_request.map(sqlx::types::Json))
            .fetch_optional(txn)
            .await
            .map_err(|e| DatabaseError::new("try_update_controller_state", e))?;

    Ok(match query_result {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    outcome: PersistentStateHandlerOutcome,
) -> DatabaseResult<()> {
    sqlx::query("UPDATE power_shelves SET controller_state_outcome = $1 WHERE id = $2")
        .bind(sqlx::types::Json(outcome))
        .bind(power_shelf_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("update_controller_state_outcome", e))?;

    Ok(())
}

/// `find_maintenance_requests` reads pending requests for the supplied shelves.
/// Missing shelves and `NULL` requests are omitted; requests that cannot be
/// decoded return an error. Read related controller state in the same snapshot
/// to keep the state and requests consistent.
pub async fn find_maintenance_requests(
    txn: impl DbReader<'_>,
    ids: &[PowerShelfId],
) -> DatabaseResult<HashMap<PowerShelfId, PowerShelfMaintenanceRequest>> {
    let requests = sqlx::query_as::<
        _,
        (
            PowerShelfId,
            sqlx::types::Json<PowerShelfMaintenanceRequest>,
        ),
    >(
        "SELECT id, power_shelf_maintenance_requested || jsonb_build_object('action_id', (SELECT id FROM cm_actions WHERE power_shelf_id = power_shelves.id AND request_key = power_shelves.power_shelf_maintenance_requested->>'requested_at')) AS power_shelf_maintenance_requested FROM power_shelves
             WHERE id = ANY($1) AND power_shelf_maintenance_requested IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(txn)
    .await
    .map_err(|error| DatabaseError::new("power_shelf::find_maintenance_requests", error))?;

    Ok(requests
        .into_iter()
        .map(|(id, request)| (id, request.0))
        .collect())
}

pub async fn set_power_shelf_maintenance_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    initiator: &str,
    operation: PowerShelfMaintenanceOperation,
) -> DatabaseResult<()> {
    let req = PowerShelfMaintenanceRequest {
        action_id: None,
        requested_at: Utc::now(),
        initiator: initiator.to_string(),
        operation,
    };
    crate::cm_action::set_maintenance(
        txn,
        crate::cm_action::Target::PowerShelf(&power_shelf_id),
        &req,
    )
    .await
}

/// Records a request to start decommissioning when the power shelf is Ready.
pub async fn set_decommission_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<()> {
    const QUERY: &str =
        "UPDATE power_shelves SET decommission_requested = TRUE WHERE id = $1 RETURNING id";
    sqlx::query_as::<_, PowerShelfId>(QUERY)
        .bind(power_shelf_id)
        .fetch_one(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::new("set_decommission_requested", error))
}

pub async fn clear_decommission_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<()> {
    const QUERY: &str = "UPDATE power_shelves
        SET decommission_requested = FALSE
        WHERE id = $1
        RETURNING id";
    sqlx::query_as::<_, PowerShelfId>(QUERY)
        .bind(power_shelf_id)
        .fetch_one(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::new("clear_decommission_requested", error))
}

/// Clears only the maintenance request that the controller completed.
/// A missing power shelf or a different pending request returns `NotApplied`.
pub async fn clear_power_shelf_maintenance_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    request: &PowerShelfMaintenanceRequest,
) -> DatabaseResult<crate::ConditionalWrite<(), crate::MaintenanceRequestNotCurrent>> {
    crate::cm_action::clear_maintenance(
        txn,
        crate::cm_action::Target::PowerShelf(&power_shelf_id),
        request,
        request.action_id,
    )
    .await
}

/// Record an operator force-converge request against a power shelf's BMC (PMC)
///. The power-shelf state controller consumes it on its next sweep.
/// Mirrors [`crate::switch::set_bmc_credential_rotation_requested`].
pub async fn set_bmc_credential_rotation_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<()> {
    let query = "UPDATE power_shelves SET bmc_credential_rotation_requested = true WHERE id = $1 RETURNING id";
    sqlx::query_scalar::<_, PowerShelfId>(query)
        .bind(power_shelf_id)
        .fetch_one(txn)
        .await
        .map_err(|e| match e {
            // `RETURNING id` yields no row for an unknown power shelf; surface a
            // clean not-found rather than a generic wrapped error.
            sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                kind: "power_shelf",
                id: power_shelf_id.to_string(),
            },
            e => DatabaseError::new("power_shelf::set_bmc_credential_rotation_requested", e),
        })?;
    Ok(())
}

/// Clear a power shelf's force-converge request, committed with the
/// return to `Ready` once a forced tick settles. Mirrors
/// [`crate::switch::clear_bmc_credential_rotation_requested`].
pub async fn clear_bmc_credential_rotation_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<()> {
    let query = "UPDATE power_shelves SET bmc_credential_rotation_requested = false WHERE id = $1 RETURNING id";
    sqlx::query_scalar::<_, PowerShelfId>(query)
        .bind(power_shelf_id)
        .fetch_one(txn)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                kind: "power_shelf",
                id: power_shelf_id.to_string(),
            },
            e => DatabaseError::new("power_shelf::clear_bmc_credential_rotation_requested", e),
        })?;
    Ok(())
}

/// Sets `power_shelf_reprovisioning_requested` so the Ready handler can enter
/// `ReProvisioning` when rack-firmware reprovisioning is enabled.
///
/// `activities` selects which rack maintenance phases the power shelf should wait
/// for. Empty means all activities.
pub async fn set_power_shelf_reprovisioning_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    initiator: &str,
    activities: Vec<MaintenanceActivity>,
) -> DatabaseResult<()> {
    let req = PowerShelfReprovisionRequest {
        requested_at: Utc::now(),
        initiator: initiator.to_string(),
        activities,
    };
    let query = "UPDATE power_shelves SET power_shelf_reprovisioning_requested = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, PowerShelfId>(query)
        .bind(sqlx::types::Json(req))
        .bind(power_shelf_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("set_power_shelf_reprovisioning_requested", e))?;
    Ok(())
}

/// Clears `power_shelf_reprovisioning_requested`. Typically called when
/// reprovisioning completes or is cancelled.
pub async fn clear_power_shelf_reprovisioning_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<()> {
    let query = "UPDATE power_shelves SET power_shelf_reprovisioning_requested = NULL WHERE id = $1 RETURNING id";
    sqlx::query_as::<_, PowerShelfId>(query)
        .bind(power_shelf_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("clear_power_shelf_reprovisioning_requested", e))?;
    Ok(())
}

/// Consumes `request` and records it as skipped, only while the pending request
/// still matches it. Returns whether the skip was recorded; a replaced or
/// cleared request is left untouched. The caller must keep the locked read and
/// update in the same transaction.
pub async fn skip_power_shelf_reprovisioning_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    request: &PowerShelfReprovisionRequest,
    skip: &PowerShelfRackReprovisioningSkip,
) -> DatabaseResult<bool> {
    if lock_power_shelf_reprovisioning_request(txn, power_shelf_id)
        .await?
        .as_ref()
        != Some(request)
    {
        return Ok(false);
    }

    let query = "UPDATE power_shelves SET rack_firmware_reprovisioning_skip = $1, power_shelf_reprovisioning_requested = NULL WHERE id = $2 RETURNING id";
    let _: PowerShelfId = sqlx::query_scalar(query)
        .bind(sqlx::types::Json(skip))
        .bind(power_shelf_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new("skip_power_shelf_reprovisioning_requested", e))?;
    Ok(true)
}

async fn lock_power_shelf_reprovisioning_request(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
) -> DatabaseResult<Option<PowerShelfReprovisionRequest>> {
    let query =
        "SELECT power_shelf_reprovisioning_requested FROM power_shelves WHERE id = $1 FOR UPDATE";
    let current_request = sqlx::query_scalar::<
        _,
        Option<sqlx::types::Json<Option<PowerShelfReprovisionRequest>>>,
    >(query)
    .bind(power_shelf_id)
    .fetch_optional(&mut *txn)
    .await
    .map_err(|e| DatabaseError::new("lock_power_shelf_reprovisioning_request", e))?
    .flatten()
    .and_then(|request| request.0);
    Ok(current_request)
}

/// Clears the recorded rack reprovisioning skip once a later request is admitted.
/// Returns false if the shelf is missing or its pending request no longer matches
/// `request`. The caller must commit the request check, skip clear, and controller
/// transition in the same transaction.
pub async fn clear_rack_firmware_reprovisioning_skip(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    request: &PowerShelfReprovisionRequest,
) -> DatabaseResult<bool> {
    if lock_power_shelf_reprovisioning_request(txn, power_shelf_id)
        .await?
        .as_ref()
        != Some(request)
    {
        return Ok(false);
    }
    let query = "UPDATE power_shelves SET rack_firmware_reprovisioning_skip = NULL WHERE id = $1";
    sqlx::query(query)
        .bind(power_shelf_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("clear_rack_firmware_reprovisioning_skip", e))?;
    Ok(true)
}

/// Clears a rack-owned reprovisioning request before the power shelf leaves
/// `Ready`.
///
/// Returns whether the request was cleared. Once the power-shelf controller
/// has started reprovisioning, it owns the request and unwinds it after
/// observing the parent rack in `Error`.
pub async fn clear_ready_power_shelf_reprovisioning_requested(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    initiator: &str,
) -> DatabaseResult<bool> {
    let query = r#"UPDATE power_shelves
        SET power_shelf_reprovisioning_requested = NULL
        WHERE id = $1
          AND controller_state->>'state' = 'ready'
          AND power_shelf_reprovisioning_requested->>'initiator' = $2
        RETURNING id"#;
    let cleared = sqlx::query_as::<_, PowerShelfId>(query)
        .bind(power_shelf_id)
        .bind(initiator)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("clear_ready_power_shelf_reprovisioning_requested", e))?;
    Ok(cleared.is_some())
}

/// Sets `firmware_upgrade_status` on the power shelf. Call from rack maintenance
/// to report upgrade progress. `WaitingForRackFirmwareUpgrade` reads this:
/// Completed → Ready, Failed → Error.
pub async fn update_firmware_upgrade_status(
    txn: &mut PgConnection,
    power_shelf_id: PowerShelfId,
    status: Option<&RackFirmwareUpgradeStatus>,
) -> DatabaseResult<()> {
    let query = "UPDATE power_shelves SET firmware_upgrade_status = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, PowerShelfId>(query)
        .bind(status.map(|s| sqlx::types::Json(s.clone())))
        .bind(power_shelf_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("update_firmware_upgrade_status", e))?;
    Ok(())
}

/// Sets `nvlink_domain_uuid` for one rack scoped power shelf.
/// Soft-deleted shelves retain their previous value.
/// Returns the active shelves whose stored value changed.
pub async fn update_nvlink_domain_uuid_for_rack(
    txn: &mut PgConnection,
    rack_id: &RackId,
    nvlink_domain_uuid: NvLinkDomainId,
) -> DatabaseResult<Vec<PowerShelfId>> {
    sqlx::query_scalar(
        r#"
        UPDATE power_shelves
        SET nvlink_domain_uuid = $1
        WHERE rack_id = $2
          AND deleted IS NULL
          AND nvlink_domain_uuid IS DISTINCT FROM $1
        RETURNING id
        "#,
    )
    .bind(nvlink_domain_uuid)
    .bind(rack_id)
    .fetch_all(txn)
    .await
    .map_err(|error| DatabaseError::new("update_nvlink_domain_uuid_for_rack", error))
}

/// Racks in `expected` with a live power shelf whose `nvlink_domain_uuid` is
/// missing or differs from the expected one.
pub async fn find_racks_with_stale_nvlink_domain_uuid(
    db: impl DbReader<'_>,
    expected: &[(RackId, NvLinkDomainId)],
) -> DatabaseResult<Vec<RackId>> {
    let (rack_ids, domain_uuids): (Vec<&RackId>, Vec<NvLinkDomainId>) = expected
        .iter()
        .map(|(rack_id, domain_uuid)| (rack_id, *domain_uuid))
        .unzip();
    sqlx::query_scalar(
        r#"
        SELECT DISTINCT p.rack_id
        FROM power_shelves p
        JOIN UNNEST($1::text[], $2::uuid[]) AS r(rack_id, nvlink_domain_uuid)
          ON p.rack_id = r.rack_id
        WHERE p.deleted IS NULL
          AND p.nvlink_domain_uuid IS DISTINCT FROM r.nvlink_domain_uuid
        "#,
    )
    .bind(rack_ids)
    .bind(domain_uuids)
    .fetch_all(db)
    .await
    .map_err(|error| DatabaseError::new("find_racks_with_stale_nvlink_domain_uuid", error))
}

pub async fn mark_as_deleted<'a>(
    power_shelf: &'a mut PowerShelf,
    txn: &mut PgConnection,
) -> DatabaseResult<&'a mut PowerShelf> {
    let now = Utc::now();
    power_shelf.deleted = Some(now);

    sqlx::query("UPDATE power_shelves SET deleted = $1 WHERE id = $2")
        .bind(now)
        .bind(power_shelf.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("mark_as_deleted", e))?;

    Ok(power_shelf)
}

pub async fn final_delete(
    power_shelf_id: PowerShelfId,
    txn: &mut PgConnection,
) -> DatabaseResult<PowerShelfId> {
    let query =
        sqlx::query_as::<_, PowerShelfId>("DELETE FROM power_shelves WHERE id = $1 RETURNING id");

    let power_shelf: PowerShelfId = query
        .bind(power_shelf_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::new("final_delete", e))?;
    crate::firmware_baseline::delete_assignments(
        txn,
        &FirmwareBaselineScope::Device(DeviceId::PowerShelf(power_shelf)),
    )
    .await?;

    Ok(power_shelf)
}

pub async fn update(
    power_shelf: &PowerShelf,
    txn: &mut PgConnection,
) -> DatabaseResult<PowerShelf> {
    sqlx::query("UPDATE power_shelves SET status = $1 WHERE id = $2")
        .bind(sqlx::types::Json(&power_shelf.status))
        .bind(power_shelf.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("update", e))?;

    Ok(power_shelf.clone())
}

use std::net::IpAddr;

use carbide_uuid::rack::RackId;
use mac_address::MacAddress;

/// Resolve PowerShelfIds to BMC/PMC IPs.
///
/// This is [`find_power_shelf_endpoints_by_ids`] without the PMC MAC, so both
/// share one set of identity checks. See that function for which interface is
/// accepted and which shelves do not resolve.
pub async fn find_bmc_ips_by_power_shelf_ids(
    db: impl crate::db_read::DbReader<'_>,
    power_shelf_ids: &[PowerShelfId],
) -> DatabaseResult<Vec<(PowerShelfId, IpAddr)>> {
    Ok(find_power_shelf_endpoints_by_ids(db, power_shelf_ids)
        .await?
        .into_iter()
        .map(|row| (row.power_shelf_id, row.pmc_ip))
        .collect())
}

/// Full endpoint info for a power shelf: PMC MAC and PMC IP.
#[derive(Debug, sqlx::FromRow)]
pub struct PowerShelfEndpointRow {
    pub power_shelf_id: PowerShelfId,
    pub pmc_mac: MacAddress,
    pub pmc_ip: IpAddr,
}

/// Resolve PowerShelfIds to PMC MAC + IP.
///
/// An ingested shelf always has `power_shelves.bmc_mac_address` recorded, so the
/// stored MAC is never NULL. A shelf is tied to its expected record by that
/// `bmc_mac_address`, and the endpoint must come from the shelf's own `Bmc`
/// interface (the same link discovery uses for `bmc_info`) whose MAC equals
/// that stored MAC. An interface merely sharing the MAC, such as one on another
/// segment or linked to nothing, is ignored. A shelf linked to a `Bmc`
/// interface with a different MAC has conflicting identity and does not
/// resolve. `DISTINCT ON` collapses a PMC interface with multiple addresses,
/// and the `family(mia.address), mia.address` tie-break deterministically keeps
/// the IPv4 address (then the lowest).
pub async fn find_power_shelf_endpoints_by_ids(
    db: impl crate::db_read::DbReader<'_>,
    power_shelf_ids: &[PowerShelfId],
) -> DatabaseResult<Vec<PowerShelfEndpointRow>> {
    let sql = r#"
        SELECT DISTINCT ON (ps.id)
            ps.id                AS power_shelf_id,
            eps.bmc_mac_address  AS pmc_mac,
            mia.address          AS pmc_ip
        FROM power_shelves ps
        JOIN expected_power_shelves eps ON eps.bmc_mac_address = ps.bmc_mac_address
        JOIN machine_interfaces mi
            ON mi.power_shelf_id = ps.id
           AND mi.interface_type = 'Bmc'
           AND mi.mac_address = ps.bmc_mac_address
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE ps.id = ANY($1)
          AND NOT EXISTS (
              SELECT 1
              FROM machine_interfaces other
              WHERE other.power_shelf_id = ps.id
                AND other.interface_type = 'Bmc'
                AND other.mac_address <> ps.bmc_mac_address
          )
        ORDER BY ps.id, family(mia.address), mia.address
    "#;

    sqlx::query_as(sql)
        .bind(power_shelf_ids)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("power_shelf::find_power_shelf_endpoints_by_ids", err))
}

/// Endpoint info (PMC MAC + PMC IP) for a power shelf that may not be ingested
/// yet.
#[derive(Debug, sqlx::FromRow)]
pub struct PreIngestionPowerShelfEndpointRow {
    pub pmc_mac: MacAddress,
    pub pmc_ip: IpAddr,
}

/// Resolve PMC MACs to endpoint info (PMC MAC + IP) for power shelves that may
/// not be ingested yet.
///
/// Anchored on `expected_power_shelves.bmc_mac_address` instead of a
/// `power_shelves` row, so it works before ingestion creates the power shelf.
///
/// Unlike [`find_power_shelf_endpoints_by_ids`], this does not require the
/// interface to be the shelf's own linked `Bmc` interface: before ingestion
/// there is no shelf to own it, so the interface is found by MAC alone. Callers
/// that have an ingested shelf ID should use the ID lookup, which also rejects
/// an interface that does not belong to the shelf. `DISTINCT ON
/// (eps.bmc_mac_address)` collapses duplicate address rows, and the
/// `family(mia.address), mia.address` tie-break makes the retained `pmc_ip`
/// deterministic: it selects the IPv4 management address (then the lowest
/// address) when a PMC interface has both an IPv4 and an IPv6 row, matching the
/// selection used by [`find_by_id`]'s `bmc_info` resolution.
pub async fn find_power_shelf_endpoints_by_bmc_macs(
    db: impl crate::db_read::DbReader<'_>,
    pmc_macs: &[MacAddress],
) -> DatabaseResult<Vec<PreIngestionPowerShelfEndpointRow>> {
    let sql = r#"
        SELECT DISTINCT ON (eps.bmc_mac_address)
            eps.bmc_mac_address  AS pmc_mac,
            mia.address          AS pmc_ip
        FROM expected_power_shelves eps
        JOIN machine_interfaces mi ON mi.mac_address = eps.bmc_mac_address
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE eps.bmc_mac_address = ANY($1)
        ORDER BY eps.bmc_mac_address, family(mia.address), mia.address
    "#;

    sqlx::query_as(sql)
        .bind(pmc_macs)
        .fetch_all(db)
        .await
        .map_err(|err| {
            DatabaseError::new("power_shelf::find_power_shelf_endpoints_by_bmc_macs", err)
        })
}

pub async fn update_metadata(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
    expected_version: ConfigVersion,
    metadata: Metadata,
) -> Result<(), DatabaseError> {
    let next_version = expected_version.increment();

    let query = "UPDATE power_shelves SET
            version=$1,
            name=$2, description=$3, labels=$4::jsonb
            WHERE id=$5 AND version=$6
            RETURNING id";

    let query_result: Result<(PowerShelfId,), _> = sqlx::query_as(query)
        .bind(next_version)
        .bind(&metadata.name)
        .bind(&metadata.description)
        .bind(sqlx::types::Json(&metadata.labels))
        .bind(power_shelf_id)
        .bind(expected_version)
        .fetch_one(txn)
        .await;

    match query_result {
        Ok((_id,)) => Ok(()),
        Err(e) => Err(match e {
            sqlx::Error::RowNotFound => DatabaseError::ConcurrentModificationError(
                "power_shelf",
                expected_version.to_string(),
            ),
            e => DatabaseError::query(query, e),
        }),
    }
}

/// A power shelf resolved by its BMC MAC address, along with the rack it
/// belongs to. Used by the Component Manager state controller wrapper to
/// build a rack-level `MaintenanceScope` for the power shelves it's been
/// asked to act on.
#[derive(Debug, sqlx::FromRow)]
pub struct PowerShelfIdByBmcMac {
    pub bmc_mac_address: MacAddress,
    pub id: PowerShelfId,
    pub rack_id: Option<RackId>,
}

/// Resolve BMC MAC addresses to `PowerShelfId`s + `rack_id`s.
pub async fn find_ids_by_bmc_macs(
    db: impl crate::db_read::DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<PowerShelfIdByBmcMac>> {
    let sql = r#"
        SELECT ps.bmc_mac_address, ps.id, ps.rack_id
        FROM power_shelves ps
        WHERE ps.bmc_mac_address = ANY($1)
    "#;

    sqlx::query_as(sql)
        .bind(macs)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("power_shelf::find_ids_by_bmc_macs", err))
}

/// RMS identity for a power shelf, including rack profile context for node
/// descriptor construction.
#[derive(Debug, sqlx::FromRow)]
pub struct PowerShelfRmsIdentity {
    pub id: String,
    pub bmc_mac_address: MacAddress,
    pub rack_id: Option<RackId>,
    pub rack_profile_id: Option<RackProfileId>,
}

/// Look up RMS identities and rack profile context for power shelves by their
/// BMC MAC addresses.
pub async fn find_rms_identities_by_macs(
    db: impl crate::db_read::DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<PowerShelfRmsIdentity>> {
    let sql = r#"
        SELECT
            ps.id::text,
            ps.bmc_mac_address,
            ps.rack_id,
            r.rack_profile_id
        FROM power_shelves ps
        LEFT JOIN racks r ON r.id = ps.rack_id
        WHERE ps.bmc_mac_address = ANY($1)
    "#;

    sqlx::query_as(sql)
        .bind(macs)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("power_shelf::find_rms_identities_by_macs", err))
}

pub async fn insert_health_report(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
    mode: HealthReportApplyMode,
    health_report: &HealthReport,
) -> Result<(), DatabaseError> {
    crate::health_report::insert_health_report(
        txn,
        "power_shelves",
        power_shelf_id,
        mode,
        health_report,
    )
    .await
}

pub async fn remove_health_report(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
    mode: HealthReportApplyMode,
    source: &str,
) -> Result<(), DatabaseError> {
    crate::health_report::remove_health_report(txn, "power_shelves", power_shelf_id, mode, source)
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use mac_address::MacAddress;
    use model::expected_power_shelf::ExpectedPowerShelf;
    use model::power_shelf::PowerShelfConfig;

    use super::*;
    use crate::TransactionVending as _;
    use crate::test_support::power_shelf::{create_seeded, create_seeded_with_config, seeded_id};

    #[crate::sqlx_test]
    async fn rack_domain_update_is_idempotent_and_excludes_deleted_shelves(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use model::rack::RackConfig;

        let rack_id = RackId::new("rack-nvlink-domain");
        let mut txn = pool.txn_begin().await?;
        crate::rack::create(
            txn.as_mut(),
            &rack_id,
            Some(&RackProfileId::new("NVL72")),
            &RackConfig::default(),
            None,
        )
        .await?;

        for (seed, name) in [
            (21, "rack shelf 1"),
            (22, "rack shelf 2"),
            (23, "deleted rack shelf"),
        ] {
            let mut shelf = create_seeded(&mut txn, seed, name).await?;
            sqlx::query("UPDATE power_shelves SET rack_id = $1 WHERE id = $2")
                .bind(&rack_id)
                .bind(shelf.id)
                .execute(txn.as_mut())
                .await?;
            if seed == 23 {
                mark_as_deleted(&mut shelf, txn.as_mut()).await?;
            }
        }

        let first_domain: NvLinkDomainId = "11111111-1111-1111-1111-111111111111".parse()?;
        let replacement_domain: NvLinkDomainId = "33333333-3333-3333-3333-333333333333".parse()?;

        for (scenario, domain_uuid, expected_changes) in [
            ("initial observation", first_domain, 2),
            ("repeated observation", first_domain, 0),
            ("replacement observation", replacement_domain, 2),
        ] {
            let changed =
                update_nvlink_domain_uuid_for_rack(txn.as_mut(), &rack_id, domain_uuid).await?;
            assert_eq!(changed.len(), expected_changes, "{scenario}");
        }

        let loaded = find_by_id(&mut txn, &seeded_id(21))
            .await?
            .expect("shelf should exist");
        assert_eq!(loaded.nvlink_domain_uuid, Some(replacement_domain));

        let counts: (i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*) FILTER (
                    WHERE deleted IS NULL AND nvlink_domain_uuid = $1
                ),
                COUNT(*) FILTER (
                    WHERE deleted IS NOT NULL AND nvlink_domain_uuid IS NULL
                )
            FROM power_shelves
            WHERE rack_id = $2
            "#,
        )
        .bind(replacement_domain)
        .bind(&rack_id)
        .fetch_one(txn.as_mut())
        .await?;
        assert_eq!(counts, (2, 1));

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn stale_rack_domain_lookup_flags_live_shelves_missing_the_domain(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let expected_domain: NvLinkDomainId = "11111111-1111-1111-1111-111111111111".parse()?;
        let other_domain: NvLinkDomainId = "22222222-2222-2222-2222-222222222222".parse()?;
        let mut txn = pool.txn_begin().await?;

        for (rack, seed, stored_domain, deleted) in [
            ("rack-missing", 31, None, false),
            ("rack-differing", 32, Some(other_domain), false),
            ("rack-matching", 33, Some(expected_domain), false),
            ("rack-deleted", 34, None, true),
            ("rack-unlisted", 35, None, false),
        ] {
            let mut shelf = create_seeded(&mut txn, seed, rack).await?;
            sqlx::query(
                "UPDATE power_shelves SET rack_id = $1, nvlink_domain_uuid = $2 WHERE id = $3",
            )
            .bind(RackId::new(rack))
            .bind(stored_domain)
            .bind(shelf.id)
            .execute(txn.as_mut())
            .await?;
            if deleted {
                mark_as_deleted(&mut shelf, txn.as_mut()).await?;
            }
        }

        let expected: Vec<(RackId, NvLinkDomainId)> = [
            "rack-missing",
            "rack-differing",
            "rack-matching",
            "rack-deleted",
        ]
        .into_iter()
        .map(|rack| (RackId::new(rack), expected_domain))
        .collect();
        let mut stale = find_racks_with_stale_nvlink_domain_uuid(txn.as_mut(), &expected).await?;
        stale.sort();
        assert_eq!(
            stale,
            vec![RackId::new("rack-differing"), RackId::new("rack-missing")]
        );

        txn.rollback().await?;
        Ok(())
    }

    /// The power-shelf load query must surface `bmc_info` (PMC MAC + IP +
    /// machine-interface id) resolved from the BMC machine_interface linked
    /// back to the shelf (`power_shelf_id` + `interface_type = 'Bmc'`),
    /// regardless of which network segment the interface lives on. A shelf with
    /// only a non-BMC interface must load with `bmc_info == None`.
    #[crate::sqlx_test]
    async fn test_find_by_populates_bmc_info(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use carbide_uuid::machine::MachineInterfaceId;
        use carbide_uuid::network::NetworkSegmentId;
        use model::allocation_type::AllocationType;

        let mut txn = pool.txn_begin().await?;

        let shelf = create_seeded(&mut txn, 10, "BMC info shelf").await?;
        let other = create_seeded(&mut txn, 11, "Data-only shelf").await?;

        // A non-underlay segment on purpose: resolution must not depend on the
        // segment type, only on the BMC link back to the shelf.
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ($1, 'V1-T0', 'tenant') RETURNING id",
        )
        .bind("power-shelf-bmc-info")
        .fetch_one(txn.as_mut())
        .await?;

        let pmc_mac = "02:00:00:00:0a:01";
        let pmc_ip: IpAddr = "10.20.30.40".parse()?;
        let bmc_interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (power_shelf_id, association_type, segment_id, mac_address,
                  primary_interface, hostname, interface_type)
             VALUES ($1, 'PowerShelf', $2, $3::macaddr, false, 'pmc', 'Bmc')
             RETURNING id",
        )
        .bind(shelf.id)
        .bind(segment_id)
        .bind(pmc_mac)
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            bmc_interface_id,
            pmc_ip,
            AllocationType::Dhcp,
        )
        .await?;

        // A 'Data' interface linked to a different shelf must be ignored.
        let data_interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (power_shelf_id, association_type, segment_id, mac_address,
                  primary_interface, hostname, interface_type)
             VALUES ($1, 'PowerShelf', $2, $3::macaddr, false, 'data', 'Data')
             RETURNING id",
        )
        .bind(other.id)
        .bind(segment_id)
        .bind("02:00:00:00:0a:02")
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            data_interface_id,
            "10.20.30.41".parse::<IpAddr>()?,
            AllocationType::Dhcp,
        )
        .await?;

        let loaded = find_by_id(&mut txn, &shelf.id)
            .await?
            .expect("power shelf should exist");
        let bmc_info = loaded
            .bmc_info
            .expect("shelf load should populate bmc_info from the BMC interface");
        assert_eq!(bmc_info.machine_interface_id, Some(bmc_interface_id));
        assert_eq!(bmc_info.mac, Some(pmc_mac.parse()?));
        assert_eq!(bmc_info.ip, Some(pmc_ip));

        // The shelf whose only interface is `Data` must load without bmc_info.
        let other_loaded = find_by_id(&mut txn, &other.id)
            .await?
            .expect("power shelf should exist");
        assert!(
            other_loaded.bmc_info.is_none(),
            "a shelf with only a non-BMC interface must not surface bmc_info"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_power_shelf_database_operations(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let power_shelf = create_seeded_with_config(
            &mut txn,
            20,
            "Database Test Power Shelf",
            Some(6000),
            Some(480),
        )
        .await?;
        let power_shelf_id = power_shelf.id;

        assert_eq!(power_shelf_id, seeded_id(20));
        assert_eq!(power_shelf.config.name, "Database Test Power Shelf");
        assert_eq!(power_shelf.config.capacity, Some(6000));
        assert_eq!(power_shelf.config.voltage, Some(480));

        let found_power_shelves = find_by(
            &mut txn,
            crate::ObjectColumnFilter::One(IdColumn, &power_shelf_id),
        )
        .await?;

        assert_eq!(found_power_shelves.len(), 1);
        let mut found_power_shelf = found_power_shelves[0].clone();
        assert_eq!(found_power_shelf.id, power_shelf_id);
        assert_eq!(found_power_shelf.config.name, "Database Test Power Shelf");

        let deleted_power_shelf = mark_as_deleted(&mut found_power_shelf, &mut txn).await?;
        assert!(deleted_power_shelf.deleted.is_some());
        assert!(deleted_power_shelf.is_marked_as_deleted());

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_power_shelf_status_update(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let mut power_shelf = create_seeded_with_config(
            &mut txn,
            21,
            "Status Test Power Shelf",
            Some(5000),
            Some(240),
        )
        .await?;

        let status = model::power_shelf::PowerShelfStatus {
            shelf_name: "Status Test Power Shelf".to_string(),
            power_state: "on".to_string(),
            health_status: "ok".to_string(),
        };

        power_shelf.status = Some(status.clone());
        let updated_power_shelf = update(&power_shelf, &mut txn).await?;

        assert!(updated_power_shelf.status.is_some());
        let updated_status = updated_power_shelf.status.as_ref().unwrap();
        assert_eq!(updated_status.shelf_name, "Status Test Power Shelf");
        assert_eq!(updated_status.power_state, "on");
        assert_eq!(updated_status.health_status, "ok");

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_power_shelf_controller_state_transitions(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let power_shelf = create_seeded_with_config(
            &mut txn,
            22,
            "Controller State Test Power Shelf",
            Some(5000),
            Some(240),
        )
        .await?;
        let power_shelf_id = power_shelf.id;

        let initial_state = &power_shelf.controller_state.value;
        assert!(matches!(
            initial_state,
            PowerShelfControllerState::Initializing
        ));

        let new_state = PowerShelfControllerState::Ready;
        let current_version = power_shelf.controller_state.version;

        let next_version = current_version.increment();
        let updated = try_update_controller_state(
            &mut txn,
            power_shelf_id,
            current_version,
            next_version,
            &new_state,
        )
        .await?;
        assert_eq!(
            updated,
            ConditionalWrite::Applied(()),
            "update with correct version should succeed"
        );

        let updated_power_shelves = find_by(
            &mut txn,
            crate::ObjectColumnFilter::One(IdColumn, &power_shelf_id),
        )
        .await?;

        assert_eq!(updated_power_shelves.len(), 1);
        let updated_power_shelf = &updated_power_shelves[0];
        assert!(matches!(
            updated_power_shelf.controller_state.value,
            PowerShelfControllerState::Ready
        ));

        assert_eq!(
            updated_power_shelf.controller_state.version.version_nr(),
            current_version.version_nr() + 1,
            "version should be incremented after update"
        );

        let stale_update = try_update_controller_state(
            &mut txn,
            power_shelf_id,
            current_version,
            current_version.increment(),
            &PowerShelfControllerState::Initializing,
        )
        .await?;
        assert_eq!(
            stale_update,
            ConditionalWrite::NotApplied(ControllerStateNotCurrent),
            "update with stale version should be rejected"
        );

        let new_version = updated_power_shelf.controller_state.version;
        let updated_again = try_update_controller_state(
            &mut txn,
            power_shelf_id,
            new_version,
            new_version.increment(),
            &PowerShelfControllerState::Initializing,
        )
        .await?;
        assert_eq!(
            updated_again,
            ConditionalWrite::Applied(()),
            "update with current version should succeed"
        );

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_power_shelf_list_segment_ids(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let configs = [
            ("List Test Power Shelf 1", 5000, 240),
            ("List Test Power Shelf 2", 3000, 120),
            ("List Test Power Shelf 3", 4000, 208),
        ];

        let mut created_ids = Vec::new();

        for (index, (name, capacity, voltage)) in configs.into_iter().enumerate() {
            let power_shelf = create_seeded_with_config(
                &mut txn,
                30 + index as u8,
                name,
                Some(capacity),
                Some(voltage),
            )
            .await?;
            created_ids.push(power_shelf.id);
        }

        let listed_ids = find_ids(
            txn.as_mut(),
            model::power_shelf::PowerShelfSearchFilter {
                rack_id: None,
                deleted: model::DeletedFilter::Include,
                controller_state: None,
                bmc_mac: None,
            },
        )
        .await?;

        for created_id in &created_ids {
            assert!(listed_ids.contains(created_id));
        }

        assert!(listed_ids.len() >= created_ids.len());

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_power_shelf_controller_state_outcome(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let power_shelf = create_seeded_with_config(
            &mut txn,
            40,
            "Outcome Test Power Shelf",
            Some(5000),
            Some(240),
        )
        .await?;
        let power_shelf_id = power_shelf.id;

        let outcome = model::controller_outcome::PersistentStateHandlerOutcome::Transition {
            source_ref: None,
        };

        update_controller_state_outcome(&mut txn, power_shelf_id, outcome).await?;

        let updated_power_shelves = find_by(
            &mut txn,
            crate::ObjectColumnFilter::One(IdColumn, &power_shelf_id),
        )
        .await?;

        assert_eq!(updated_power_shelves.len(), 1);
        let updated_power_shelf = &updated_power_shelves[0];
        assert!(updated_power_shelf.controller_state_outcome.is_some());

        let updated_outcome = updated_power_shelf
            .controller_state_outcome
            .as_ref()
            .unwrap();
        assert!(matches!(
            updated_outcome,
            model::controller_outcome::PersistentStateHandlerOutcome::Transition { .. }
        ));

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_set_power_shelf_maintenance_requested_power_on(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 1, "PowerOn shelf").await?;
        assert!(
            shelf.power_shelf_maintenance_requested.is_none(),
            "freshly created power shelf should have no maintenance request"
        );

        set_power_shelf_maintenance_requested(
            &mut txn,
            shelf.id,
            "operator (TICKET-123)",
            PowerShelfMaintenanceOperation::PowerOn,
        )
        .await?;

        let reloaded = find_by_id(&mut txn, &shelf.id).await?.unwrap();
        let request = reloaded
            .power_shelf_maintenance_requested
            .expect("expected a maintenance request to be persisted");
        assert_eq!(
            request.operation,
            PowerShelfMaintenanceOperation::PowerOn,
            "operation should round-trip as PowerOn"
        );
        assert_eq!(request.initiator, "operator (TICKET-123)");

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_set_power_shelf_maintenance_requested_power_off(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 2, "PowerOff shelf").await?;

        set_power_shelf_maintenance_requested(
            &mut txn,
            shelf.id,
            "admin-cli",
            PowerShelfMaintenanceOperation::PowerOff { graceful: false },
        )
        .await?;

        let reloaded = find_by_id(&mut txn, &shelf.id).await?.unwrap();
        let request = reloaded
            .power_shelf_maintenance_requested
            .expect("expected a maintenance request to be persisted");
        assert_eq!(
            request.operation,
            PowerShelfMaintenanceOperation::PowerOff { graceful: false },
            "operation should round-trip as PowerOff, including the forced flag"
        );
        assert_eq!(request.initiator, "admin-cli");

        Ok(())
    }

    /// Calling `set_power_shelf_maintenance_requested` a second time should
    /// overwrite the previous request (e.g., switching from PowerOn to
    /// PowerOff before the controller has acted on it).
    #[crate::sqlx_test]
    async fn test_set_power_shelf_maintenance_requested_overwrites(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 3, "Overwrite shelf").await?;

        set_power_shelf_maintenance_requested(
            &mut txn,
            shelf.id,
            "first",
            PowerShelfMaintenanceOperation::PowerOn,
        )
        .await?;
        set_power_shelf_maintenance_requested(
            &mut txn,
            shelf.id,
            "second",
            PowerShelfMaintenanceOperation::PowerOff { graceful: true },
        )
        .await?;

        let reloaded = find_by_id(&mut txn, &shelf.id).await?.unwrap();
        let request = reloaded
            .power_shelf_maintenance_requested
            .expect("expected the second maintenance request to be persisted");
        assert_eq!(
            request.operation,
            PowerShelfMaintenanceOperation::PowerOff { graceful: true }
        );
        assert_eq!(request.initiator, "second");

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_clear_power_shelf_maintenance_requested(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 4, "Clear shelf").await?;

        // Test clearing both flavors of operation.
        for operation in [
            PowerShelfMaintenanceOperation::PowerOn,
            PowerShelfMaintenanceOperation::PowerOff { graceful: true },
        ] {
            set_power_shelf_maintenance_requested(&mut txn, shelf.id, "operator", operation)
                .await?;
            let request = find_by_id(&mut txn, &shelf.id)
                .await?
                .unwrap()
                .power_shelf_maintenance_requested
                .expect("request should be set before clear");

            assert_eq!(
                clear_power_shelf_maintenance_requested(&mut txn, shelf.id, &request).await?,
                crate::ConditionalWrite::Applied(())
            );
            assert!(
                find_by_id(&mut txn, &shelf.id)
                    .await?
                    .unwrap()
                    .power_shelf_maintenance_requested
                    .is_none(),
                "request should be cleared after clear (op={:?})",
                operation
            );
        }

        Ok(())
    }

    /// Clearing an absent maintenance request returns `NotApplied` and leaves
    /// the pending field unset.
    #[crate::sqlx_test]
    async fn test_clear_power_shelf_maintenance_requested_when_none(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 5, "Idempotent clear shelf").await?;
        assert!(shelf.power_shelf_maintenance_requested.is_none());

        let request = PowerShelfMaintenanceRequest {
            action_id: None,
            requested_at: Utc::now(),
            initiator: "operator".to_owned(),
            operation: PowerShelfMaintenanceOperation::PowerOn,
        };
        assert_eq!(
            clear_power_shelf_maintenance_requested(&mut txn, shelf.id, &request).await?,
            crate::ConditionalWrite::NotApplied(crate::MaintenanceRequestNotCurrent)
        );
        let reloaded = find_by_id(&mut txn, &shelf.id).await?.unwrap();
        assert!(reloaded.power_shelf_maintenance_requested.is_none());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_set_decommission_requested(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let shelf = create_seeded(&mut txn, 6, "Decommission request shelf").await?;

        set_decommission_requested(&mut txn, shelf.id).await?;
        let reloaded = find_by_id(&mut txn, &shelf.id)
            .await?
            .expect("power shelf should still exist");
        assert!(reloaded.decommission_requested);

        Ok(())
    }

    /// `create_power_shelves` skips a shelf when its BMC MAC or configured name
    /// is in this result, so it must match `find_by_bmc_mac_address`, deleted
    /// shelves included, and report `config.name` rather than the `name`
    /// column that `create` fills from the metadata name.
    #[crate::sqlx_test]
    async fn find_all_bmc_mac_addresses_and_names_matches_single_lookup(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let live_mac: MacAddress = "02:00:00:00:0c:01".parse()?;
        let deleted_mac: MacAddress = "02:00:00:00:0c:02".parse()?;
        // `power_shelves.bmc_mac_address` references `expected_power_shelves`.
        for mac in [live_mac, deleted_mac] {
            crate::expected_power_shelf::create(
                txn.as_mut(),
                ExpectedPowerShelf {
                    bmc_mac_address: mac,
                    bmc_username: "admin".to_string(),
                    bmc_password: "pw".to_string(),
                    serial_number: format!("PS-SN-{mac}"),
                    ..Default::default()
                },
            )
            .await?;
        }
        let mut shelves = Vec::new();
        for (seed, bmc_mac_address) in [(31, Some(live_mac)), (32, Some(deleted_mac)), (33, None)] {
            shelves.push(
                create(
                    txn.as_mut(),
                    &NewPowerShelf {
                        id: seeded_id(seed),
                        config: PowerShelfConfig {
                            name: format!("configured shelf {seed}"),
                            capacity: None,
                            voltage: None,
                        },
                        bmc_mac_address,
                        metadata: Some(Metadata {
                            name: format!("metadata shelf {seed}"),
                            ..Default::default()
                        }),
                        rack_id: None,
                    },
                )
                .await?,
            );
        }
        mark_as_deleted(&mut shelves[1], txn.as_mut()).await?;

        let batch = find_all_bmc_mac_addresses_and_names(txn.as_mut()).await?;

        for mac in [live_mac, deleted_mac] {
            let single = find_by_bmc_mac_address(txn.as_mut(), mac).await?;
            assert_eq!(
                batch.iter().any(|(batch_mac, _)| *batch_mac == Some(mac)),
                single.is_some(),
                "batch and single lookup disagree for {mac}"
            );
        }
        assert_eq!(batch.len(), shelves.len());
        assert_eq!(
            batch.into_iter().collect::<HashSet<_>>(),
            shelves
                .iter()
                .map(|shelf| (shelf.bmc_mac_address, shelf.config.name.clone()))
                .collect::<HashSet<_>>()
        );

        txn.rollback().await?;
        Ok(())
    }

    /// Endpoint resolution must follow each shelf's own `bmc_mac_address`,
    /// not the blank `config.name` / `serial_number` that every shelf shares.
    /// Shelves with blank names must not resolve to another shelf's PMC,
    /// a shelf without a MAC must not resolve at all, and a dual-stack PMC
    /// resolves to its IPv4 address.
    #[crate::sqlx_test]
    async fn endpoint_resolution_follows_shelf_bmc_mac_not_name(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use carbide_uuid::machine::MachineInterfaceId;
        use carbide_uuid::network::NetworkSegmentId;
        use model::allocation_type::AllocationType;

        let mut txn = pool.txn_begin().await?;

        let mac_a: MacAddress = "02:00:00:00:0d:01".parse()?;
        let mac_b: MacAddress = "02:00:00:00:0d:02".parse()?;
        let ipv4_a: IpAddr = "10.71.149.229".parse()?;
        let ipv6_a: IpAddr = "2001:db8::229".parse()?;
        let ipv4_b: IpAddr = "10.71.149.165".parse()?;

        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ($1, 'V1-T0', 'underlay') RETURNING id",
        )
        .bind("power-shelf-endpoint-resolution")
        .fetch_one(txn.as_mut())
        .await?;

        // Both expected records and all shelves share a blank serial / name.
        let mut shelf_ids = Vec::new();
        for (seed, mac, addresses) in [
            (51, Some(mac_a), vec![ipv6_a, ipv4_a]),
            (52, Some(mac_b), vec![ipv4_b]),
            (53, None, vec![]),
        ] {
            if let Some(mac) = mac {
                crate::expected_power_shelf::create(
                    txn.as_mut(),
                    ExpectedPowerShelf {
                        bmc_mac_address: mac,
                        bmc_username: "admin".to_string(),
                        bmc_password: "pw".to_string(),
                        serial_number: String::new(),
                        ..Default::default()
                    },
                )
                .await?;
            }
            let shelf = create(
                txn.as_mut(),
                &NewPowerShelf {
                    id: seeded_id(seed),
                    config: PowerShelfConfig {
                        name: String::new(),
                        capacity: None,
                        voltage: None,
                    },
                    bmc_mac_address: mac,
                    metadata: None,
                    rack_id: None,
                },
            )
            .await?;
            shelf_ids.push(shelf.id);

            if let Some(mac) = mac {
                let interface_id: MachineInterfaceId = sqlx::query_scalar(
                    "INSERT INTO machine_interfaces
                         (power_shelf_id, association_type, segment_id, mac_address,
                          primary_interface, hostname, interface_type)
                     VALUES ($1, 'PowerShelf', $2, $3::macaddr, false, $4, 'Bmc')
                     RETURNING id",
                )
                .bind(shelf.id)
                .bind(segment_id)
                .bind(mac)
                .bind(format!("pmc-{seed}"))
                .fetch_one(txn.as_mut())
                .await?;
                for address in addresses {
                    crate::machine_interface_address::insert(
                        txn.as_mut(),
                        interface_id,
                        address,
                        AllocationType::Dhcp,
                    )
                    .await?;
                }
            }
        }
        let [shelf_a, shelf_b, shelf_no_mac] = shelf_ids[..] else {
            unreachable!("three shelves are seeded");
        };

        let endpoints =
            find_power_shelf_endpoints_by_ids(txn.as_mut(), &[shelf_a, shelf_b, shelf_no_mac])
                .await?;
        assert_eq!(
            endpoints
                .iter()
                .map(|row| (row.power_shelf_id, row.pmc_mac, row.pmc_ip))
                .collect::<HashSet<_>>(),
            HashSet::from([(shelf_a, mac_a, ipv4_a), (shelf_b, mac_b, ipv4_b)]),
            "each shelf must resolve to its own PMC, and a shelf without a MAC to none"
        );

        let bmc_ips =
            find_bmc_ips_by_power_shelf_ids(txn.as_mut(), &[shelf_a, shelf_b, shelf_no_mac])
                .await?;
        assert_eq!(
            bmc_ips.into_iter().collect::<HashSet<_>>(),
            HashSet::from([(shelf_a, ipv4_a), (shelf_b, ipv4_b)]),
        );

        let linked = crate::expected_power_shelf::find_all_linked(txn.as_mut()).await?;
        assert_eq!(
            linked
                .into_iter()
                .map(|row| (row.bmc_mac_address, row.power_shelf_id))
                .collect::<HashSet<_>>(),
            HashSet::from([(mac_a, Some(shelf_a)), (mac_b, Some(shelf_b))]),
            "expected shelves must link only to the shelf with the same BMC MAC"
        );

        txn.rollback().await?;
        Ok(())
    }

    async fn seed_underlay_segment(
        txn: &mut PgConnection,
        name: &str,
    ) -> Result<carbide_uuid::network::NetworkSegmentId, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ($1, 'V1-T0', 'underlay') RETURNING id",
        )
        .bind(name)
        .fetch_one(txn)
        .await
    }

    async fn seed_expected_shelf(
        txn: &mut PgConnection,
        mac: MacAddress,
    ) -> Result<(), Box<dyn std::error::Error>> {
        crate::expected_power_shelf::create(
            txn,
            ExpectedPowerShelf {
                bmc_mac_address: mac,
                bmc_username: "admin".to_string(),
                bmc_password: "pw".to_string(),
                serial_number: format!("EXP-{mac}"),
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    /// Adds an interface with one address. With `linked_shelf` it is the
    /// shelf's `Bmc` interface; without, it is an unrelated `Data` interface.
    async fn seed_interface(
        txn: &mut PgConnection,
        segment_id: carbide_uuid::network::NetworkSegmentId,
        mac: MacAddress,
        hostname: &str,
        linked_shelf: Option<PowerShelfId>,
        address: IpAddr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use carbide_uuid::machine::MachineInterfaceId;
        use model::allocation_type::AllocationType;

        let interface_id: MachineInterfaceId = match linked_shelf {
            Some(shelf_id) => {
                sqlx::query_scalar(
                    "INSERT INTO machine_interfaces
                         (power_shelf_id, association_type, segment_id, mac_address,
                          primary_interface, hostname, interface_type)
                     VALUES ($1, 'PowerShelf', $2, $3::macaddr, false, $4, 'Bmc')
                     RETURNING id",
                )
                .bind(shelf_id)
                .bind(segment_id)
                .bind(mac)
                .bind(hostname)
                .fetch_one(&mut *txn)
                .await?
            }
            None => {
                sqlx::query_scalar(
                    "INSERT INTO machine_interfaces
                         (segment_id, mac_address, primary_interface, hostname)
                     VALUES ($1, $2::macaddr, false, $3)
                     RETURNING id",
                )
                .bind(segment_id)
                .bind(mac)
                .bind(hostname)
                .fetch_one(&mut *txn)
                .await?
            }
        };
        crate::machine_interface_address::insert(txn, interface_id, address, AllocationType::Dhcp)
            .await?;
        Ok(())
    }

    /// The stored MAC alone must not select an endpoint.
    /// The address has to come from an interface the shelf itself owns as its
    /// `Bmc` interface, so an unrelated interface sharing the MAC is ignored,
    /// and a shelf whose linked BMC identity conflicts with its stored MAC
    /// resolves to nothing instead of another interface's address.
    #[crate::sqlx_test]
    async fn endpoint_resolution_requires_the_shelf_to_own_the_interface(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let segment_1 = seed_underlay_segment(txn.as_mut(), "owned-interface-1").await?;
        let segment_2 = seed_underlay_segment(txn.as_mut(), "owned-interface-2").await?;

        let mac_owned: MacAddress = "02:00:00:00:0e:01".parse()?;
        let mac_conflict_stored: MacAddress = "02:00:00:00:0e:02".parse()?;
        let mac_conflict_linked: MacAddress = "02:00:00:00:0e:03".parse()?;
        let mac_two_stored: MacAddress = "02:00:00:00:0e:04".parse()?;
        let mac_two_other: MacAddress = "02:00:00:00:0e:05".parse()?;
        for mac in [
            mac_owned,
            mac_conflict_stored,
            mac_conflict_linked,
            mac_two_stored,
            mac_two_other,
        ] {
            seed_expected_shelf(txn.as_mut(), mac).await?;
        }

        let mut shelf_ids = Vec::new();
        for (seed, mac) in [
            (61, mac_owned),
            (62, mac_conflict_stored),
            (63, mac_two_stored),
        ] {
            let shelf = create(
                txn.as_mut(),
                &NewPowerShelf {
                    id: seeded_id(seed),
                    config: PowerShelfConfig {
                        name: format!("owned shelf {seed}"),
                        capacity: None,
                        voltage: None,
                    },
                    bmc_mac_address: Some(mac),
                    metadata: None,
                    rack_id: None,
                },
            )
            .await?;
            shelf_ids.push(shelf.id);
        }
        let [owned, conflicting, two_identities] = shelf_ids[..] else {
            unreachable!("three shelves are seeded");
        };

        let owned_ip: IpAddr = "10.71.149.229".parse()?;
        // Owned BMC interface, plus an unrelated Data interface that shares the
        // MAC on another segment and has a lower address.
        seed_interface(
            txn.as_mut(),
            segment_1,
            mac_owned,
            "pmc-owned",
            Some(owned),
            owned_ip,
        )
        .await?;
        seed_interface(
            txn.as_mut(),
            segment_2,
            mac_owned,
            "unrelated-data",
            Some(conflicting),
            "10.71.149.100".parse()?,
        )
        .await?;

        // Stored MAC names one expected record while the linked BMC is another
        // device; an unrelated interface with the stored MAC must not rescue it.
        seed_interface(
            txn.as_mut(),
            segment_1,
            mac_conflict_linked,
            "pmc-conflict",
            Some(conflicting),
            "10.71.149.165".parse()?,
        )
        .await?;
        seed_interface(
            txn.as_mut(),
            segment_2,
            mac_conflict_stored,
            "unrelated-conflict",
            None,
            "10.71.149.101".parse()?,
        )
        .await?;

        // Two linked BMC identities: the stored one and a different MAC.
        seed_interface(
            txn.as_mut(),
            segment_1,
            mac_two_stored,
            "pmc-two-a",
            Some(two_identities),
            "10.71.149.50".parse()?,
        )
        .await?;
        seed_interface(
            txn.as_mut(),
            segment_2,
            mac_two_other,
            "pmc-two-b",
            Some(two_identities),
            "10.71.149.51".parse()?,
        )
        .await?;

        let ids = [owned, conflicting, two_identities];
        let endpoints = find_power_shelf_endpoints_by_ids(txn.as_mut(), &ids).await?;
        assert_eq!(
            endpoints
                .into_iter()
                .map(|row| (row.power_shelf_id, row.pmc_mac, row.pmc_ip))
                .collect::<Vec<_>>(),
            vec![(owned, mac_owned, owned_ip)],
            "only the shelf whose own BMC interface matches its stored MAC may resolve"
        );

        let bmc_ips = find_bmc_ips_by_power_shelf_ids(txn.as_mut(), &ids).await?;
        assert_eq!(bmc_ips, vec![(owned, owned_ip)]);

        txn.rollback().await?;
        Ok(())
    }
}
