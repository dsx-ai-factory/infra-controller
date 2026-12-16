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

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use carbide_uuid::device::DeviceId;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use chrono::prelude::*;
use config_version::{ConfigVersion, Versioned};
use health_report::{HealthReport, HealthReportApplyMode};
use mac_address::MacAddress;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::firmware_baseline::FirmwareBaselineScope;
use model::metadata::Metadata;
use model::rack::RackFirmwareUpgradeStatus;
use model::switch::{
    CONTROL_PLANE_STATE_CONFIGURED, FabricManagerState, FabricManagerStatus, NewSwitch,
    SWITCH_CONTROLLER_STATE_READY, Switch, SwitchControllerState, SwitchMaintenanceOperation,
    SwitchMaintenanceRequest, SwitchReprovisionRequest,
};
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

// Prefer the operator-declared primary NVOS port (eth0), then an addressed port,
// IPv4, lowest segment ID, address, and MAC as tiebreaks. Requires the joined
// `expected_switch_nvos_interfaces nvos_esi` row for the `is_primary` flag.
const NVOS_ENDPOINT_ORDER: &str = "
    (NOT nvos_esi.is_primary),
    (nvos_mia.address IS NULL),
    family(nvos_mia.address) NULLS LAST,
    nvos_mi.segment_id,
    nvos_mia.address NULLS LAST,
    nvos_mi.mac_address NULLS LAST
";

#[derive(Copy, Clone)]
pub struct IdColumn;
impl ColumnInfo<'_> for IdColumn {
    type TableType = Switch;
    type ColumnType = SwitchId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Copy, Clone)]
pub struct NameColumn;
impl ColumnInfo<'_> for NameColumn {
    type TableType = Switch;
    type ColumnType = String;

    fn column_name(&self) -> &'static str {
        "name"
    }
}

#[derive(Copy, Clone)]
pub struct BmcMacAddressColumn;
impl ColumnInfo<'_> for BmcMacAddressColumn {
    type TableType = Switch;
    type ColumnType = mac_address::MacAddress;

    fn column_name(&self) -> &'static str {
        "bmc_mac_address"
    }
}

#[derive(Debug, Clone, Default)]
pub struct SwitchSearchConfig {
    // pub include_history: bool, // unused
    pub controller_state: Option<String>,
    pub rack_id: Option<String>,
    pub bmc_mac_address: Option<MacAddress>,
}
pub async fn create(txn: &mut PgConnection, new_switch: &NewSwitch) -> DatabaseResult<Switch> {
    let state = SwitchControllerState::Created;
    let controller_state_version = ConfigVersion::initial();
    let version = ConfigVersion::initial();

    let default_metadata = Metadata::default();
    let expected_metadata = new_switch.metadata.as_ref().unwrap_or(&default_metadata);
    let metadata_name = match expected_metadata.name.as_str() {
        "" => new_switch.id.to_string(),
        name => name.to_string(),
    };
    let metadata = Metadata {
        name: metadata_name,
        description: expected_metadata.description.clone(),
        labels: expected_metadata.labels.clone(),
    };

    let query = sqlx::query_as::<_, SwitchId>(
        "INSERT INTO switches (id, name, config, controller_state, controller_state_version, bmc_mac_address, description, labels, version, rack_id, slot_number, tray_index) VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9, $10, $11, $12) RETURNING id",
    );
    let id = query
        .bind(new_switch.id)
        .bind(&metadata.name)
        .bind(sqlx::types::Json(&new_switch.config))
        .bind(sqlx::types::Json(&state))
        .bind(controller_state_version)
        .bind(new_switch.bmc_mac_address)
        .bind(&metadata.description)
        .bind(sqlx::types::Json(&metadata.labels))
        .bind(version)
        .bind(&new_switch.rack_id)
        .bind(new_switch.slot_number)
        .bind(new_switch.tray_index)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new("create switch", e))?;

    Ok(Switch {
        id,
        config: new_switch.config.clone(),
        status: None,
        deleted: None,
        bmc_mac_address: new_switch.bmc_mac_address,
        bmc_info: None,
        bmc_credential_rotation_requested: false,
        decommission_requested: false,
        controller_state: Versioned {
            value: state,
            version: controller_state_version,
        },
        controller_state_outcome: None,
        switch_maintenance_requested: None,
        switch_reprovisioning_requested: None,
        firmware_upgrade_status: None,
        nvos_update_status: None,
        fabric_manager_status: None,
        nvlink_domain_uuid: None,
        metadata,
        version,
        is_primary: false,
        rack_id: new_switch.rack_id.clone(),
        slot_number: new_switch.slot_number,
        tray_index: new_switch.tray_index,
        health_reports: Default::default(),
    })
}

pub async fn find_by_name(conn: impl DbReader<'_>, name: &str) -> DatabaseResult<Option<Switch>> {
    let mut switches =
        find_by(conn, ObjectColumnFilter::One(NameColumn, &name.to_string())).await?;

    if switches.is_empty() {
        Ok(None)
    } else if switches.len() == 1 {
        Ok(Some(switches.swap_remove(0)))
    } else {
        Err(DatabaseError::new(
            "Switch::find_by_name",
            sqlx::Error::Decode(
                eyre::eyre!("searching for switch {} returned multiple results", name).into(),
            ),
        ))
    }
}

/// Lock one active switch until the caller's transaction completes.
pub async fn lock_for_update(txn: &mut PgConnection, switch_id: &SwitchId) -> DatabaseResult<bool> {
    let query = "SELECT id FROM switches WHERE id = $1 AND deleted IS NULL FOR UPDATE";
    sqlx::query_as::<_, (SwitchId,)>(query)
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new(query, e))
        .map(|row| row.is_some())
}

pub async fn find_by_id(conn: impl DbReader<'_>, id: &SwitchId) -> DatabaseResult<Option<Switch>> {
    let mut switches = find_by(conn, ObjectColumnFilter::One(IdColumn, id)).await?;

    if switches.is_empty() {
        Ok(None)
    } else if switches.len() == 1 {
        Ok(Some(switches.swap_remove(0)))
    } else {
        Err(DatabaseError::new(
            "Switch::find_by_id",
            sqlx::Error::Decode(
                eyre::eyre!("searching for switch {} returned multiple results", id).into(),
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
) -> DatabaseResult<Option<Switch>> {
    let switches = find_by(
        conn,
        ObjectColumnFilter::One(BmcMacAddressColumn, &bmc_mac_address),
    )
    .await?;
    Ok(switches.into_iter().next())
}

/// BMC MAC addresses of every switch record, deleted ones included, so the
/// result matches `find_by_bmc_mac_address` for each address.
pub async fn find_all_bmc_mac_addresses(
    txn: impl DbReader<'_>,
) -> DatabaseResult<HashSet<MacAddress>> {
    let query = "SELECT bmc_mac_address FROM switches WHERE bmc_mac_address IS NOT NULL";
    let mac_addresses: Vec<MacAddress> = sqlx::query_scalar(query)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("switch::find_all_bmc_mac_addresses", e))?;
    Ok(mac_addresses.into_iter().collect())
}

pub async fn find_ids(
    txn: impl DbReader<'_>,
    filter: model::switch::SwitchSearchFilter,
) -> Result<Vec<SwitchId>, DatabaseError> {
    let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT s.id FROM switches s");

    if filter.bmc_mac.is_some() {
        qb.push(" JOIN machine_interfaces mi ON mi.switch_id = s.id");
    }

    if filter.nvos_mac.is_some() {
        qb.push(
            " JOIN expected_switch_nvos_interfaces es_nvos ON es_nvos.bmc_mac_address = s.bmc_mac_address",
        );
    }

    qb.push(" WHERE TRUE");

    if let Some(rack_id) = filter.rack_id {
        qb.push(" AND s.rack_id = ");
        qb.push_bind(rack_id);
    }

    match filter.deleted {
        model::DeletedFilter::Exclude => qb.push(" AND s.deleted IS NULL"),
        model::DeletedFilter::Only => qb.push(" AND s.deleted IS NOT NULL"),
        model::DeletedFilter::Include => &mut qb,
    };

    if let Some(state) = &filter.controller_state {
        qb.push(" AND s.controller_state->>'state' = ");
        qb.push_bind(state);
    }

    if let Some(mac) = filter.bmc_mac {
        qb.push(" AND mi.mac_address = ");
        qb.push_bind(mac);
    }

    if let Some(mac) = filter.nvos_mac {
        qb.push(" AND ");
        qb.push_bind(mac);
        qb.push(" = es_nvos.mac_address");
    }

    if let Some(ovrrd_str) = &filter.only_with_health_alert {
        qb.push(" AND health_reports->'merges' ? ");
        qb.push_bind(ovrrd_str);
        qb.push(" AND jsonb_array_length(health_reports->'merges'->");
        qb.push_bind(ovrrd_str);
        qb.push("->'alerts') > 0");
    }

    qb.build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("switch::find_ids", e))
}

/// Returns non-deleted switches in `rack_id` whose controller state is Ready and whose
/// Fabric Manager status reports `fabric_manager_state = ok` with
/// `addition_info = CONTROL_PLANE_STATE_CONFIGURED`.
pub async fn find_ready_control_plane_configured_switch_ids_in_rack(
    conn: impl DbReader<'_>,
    rack_id: &RackId,
) -> DatabaseResult<Vec<SwitchId>> {
    let query = r#"
        SELECT s.id
        FROM switches s
        WHERE s.rack_id = $1
          AND s.deleted IS NULL
          AND s.controller_state->>'state' = $2
          AND s.fabric_manager_status->>'fabric_manager_state' = $3
          AND s.fabric_manager_status->>'addition_info' = $4
    "#;

    sqlx::query_as::<_, SwitchId>(query)
        .bind(rack_id)
        .bind(SWITCH_CONTROLLER_STATE_READY)
        .bind(FabricManagerState::Ok.as_str())
        .bind(CONTROL_PLANE_STATE_CONFIGURED)
        .fetch_all(conn)
        .await
        .map_err(|e| {
            DatabaseError::new(
                "switch::find_ready_control_plane_configured_switch_ids_in_rack",
                e,
            )
        })
}

/// Base relation for loading switches. Wraps the `switches` table in a derived
/// table (aliased `switches`) that adds a `bmc_info` JSON column resolved from
/// the `Bmc` machine_interface linked back to the switch -- mirroring how the
/// machine snapshot query materializes `bmc_info` (see
/// `sql/machine_snapshots.sql.template`). Keeping the alias `switches` lets the
/// generic `FilterableQueryBuilder` filters reference unqualified columns.
const SWITCHES_WITH_BMC_INFO: &str = r#"SELECT
    id, config, status, deleted, bmc_mac_address, bmc_info,
    bmc_credential_rotation_requested, decommission_requested,
    controller_state, controller_state_version, controller_state_outcome,
    switch_maintenance_requested || jsonb_build_object('action_id', (SELECT id FROM cm_actions WHERE switch_id = switches.id AND request_key = switches.switch_maintenance_requested->>'requested_at')) AS switch_maintenance_requested, switch_reprovisioning_requested,
    firmware_upgrade_status, nvos_update_status, fabric_manager_status,
    nvlink_domain_uuid, name, description, labels, version, is_primary,
    rack_id, slot_number, tray_index, health_reports
FROM (
    SELECT s.*, bmc.json AS bmc_info
    FROM switches s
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
        WHERE bmc_i.switch_id = s.id
          AND bmc_i.interface_type = 'Bmc'
        ORDER BY bmc_i.created ASC
        LIMIT 1
    ) AS bmc ON true
) AS switches"#;

pub async fn find_by<'a, C: ColumnInfo<'a, TableType = Switch>>(
    conn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> DatabaseResult<Vec<Switch>> {
    let mut query = FilterableQueryBuilder::new(SWITCHES_WITH_BMC_INFO).filter(&filter);

    query
        .build_query_as()
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(query.sql(), e))
}

/// `try_update_controller_state` writes the switch state and `new_version`
/// when the version matches `expected_version`.
///
/// A missing switch, changed version, or stale maintenance admission returns
/// `NotApplied(ControllerStateNotCurrent)`. An already-admitted request can save
/// its progress even when the pending request has been replaced or cleared.
/// `Applied(())` leaves the write in the caller's transaction; database failures
/// remain errors.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    expected_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &SwitchControllerState,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let maintenance_request = match new_state {
        SwitchControllerState::Maintenance { request, .. } => request.as_ref(),
        _ => None,
    };
    let query_result = sqlx::query_as::<_, SwitchId>(
            "UPDATE switches SET controller_state = $1, controller_state_version = $2 WHERE id = $3 AND controller_state_version = $4 AND ($5::jsonb IS NULL OR switch_maintenance_requested = $5::jsonb - 'action_id' OR (controller_state->>'state' = 'maintenance' AND controller_state->'request' = $5::jsonb)) RETURNING id",
        )
            .bind(sqlx::types::Json(new_state))
            .bind(new_version)
            .bind(switch_id)
            .bind(expected_version)
            .bind(maintenance_request.map(sqlx::types::Json))
            .fetch_optional(txn)
            .await
            .map_err(|e| DatabaseError::new( "try_update_controller_state", e))?;

    Ok(match query_result {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    outcome: PersistentStateHandlerOutcome,
) -> DatabaseResult<()> {
    sqlx::query("UPDATE switches SET controller_state_outcome = $1 WHERE id = $2")
        .bind(sqlx::types::Json(outcome))
        .bind(switch_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("update_controller_state_outcome", e))?;

    Ok(())
}

/// Sets switch_reprovisioning_requested on the switch. Can be called from any state machine or
/// service. When the switch is in Ready state, the switch state controller will observe the flag
/// and transition to ReProvisioning::Start.
///
/// `activities` selects which rack maintenance phases the switch should wait for.
/// Empty means all activities.
pub async fn set_switch_reprovisioning_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    initiator: &str,
    activities: Vec<model::rack::MaintenanceActivity>,
) -> DatabaseResult<()> {
    let req = SwitchReprovisionRequest {
        requested_at: Utc::now(),
        initiator: initiator.to_string(),
        activities,
    };
    let query =
        "UPDATE switches SET switch_reprovisioning_requested = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, SwitchId>(query)
        .bind(sqlx::types::Json(req))
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("set_switch_reprovisioning_requested", e))?;
    Ok(())
}

/// Clears switch_reprovisioning_requested. Typically called when reprovisioning completes or is
/// cancelled.
pub async fn clear_switch_reprovisioning_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
) -> DatabaseResult<()> {
    let query =
        "UPDATE switches SET switch_reprovisioning_requested = NULL WHERE id = $1 RETURNING id";
    sqlx::query_as::<_, SwitchId>(query)
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("clear_switch_reprovisioning_requested", e))?;
    Ok(())
}

/// Records a request to start decommissioning when the switch is Ready.
pub async fn set_decommission_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
) -> DatabaseResult<()> {
    const QUERY: &str =
        "UPDATE switches SET decommission_requested = TRUE WHERE id = $1 RETURNING id";
    sqlx::query_as::<_, SwitchId>(QUERY)
        .bind(switch_id)
        .fetch_one(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::new("switch::set_decommission_requested", error))
}

/// Clears a decommission request as the controller enters the workflow.
pub async fn clear_decommission_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
) -> DatabaseResult<()> {
    const QUERY: &str =
        "UPDATE switches SET decommission_requested = FALSE WHERE id = $1 RETURNING id";
    sqlx::query_as::<_, SwitchId>(QUERY)
        .bind(switch_id)
        .fetch_one(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::new("switch::clear_decommission_requested", error))
}

/// Clears a rack-owned reprovisioning request before the switch leaves `Ready`.
///
/// Returns whether the request was cleared. Once the switch controller has
/// started reprovisioning, it owns the request and unwinds it after observing
/// the parent rack in `Error`.
pub async fn clear_ready_switch_reprovisioning_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    initiator: &str,
) -> DatabaseResult<bool> {
    let query = r#"UPDATE switches
        SET switch_reprovisioning_requested = NULL
        WHERE id = $1
          AND controller_state->>'state' = 'ready'
          AND switch_reprovisioning_requested->>'initiator' = $2
        RETURNING id"#;
    let cleared = sqlx::query_as::<_, SwitchId>(query)
        .bind(switch_id)
        .bind(initiator)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("clear_ready_switch_reprovisioning_requested", e))?;
    Ok(cleared.is_some())
}

/// `find_maintenance_requests` reads pending requests for the supplied switches.
/// Missing switches and `NULL` requests are omitted; requests that cannot be
/// decoded return an error. Read related controller state in the same snapshot
/// to keep the state and requests consistent.
pub async fn find_maintenance_requests(
    txn: impl DbReader<'_>,
    ids: &[SwitchId],
) -> DatabaseResult<HashMap<SwitchId, SwitchMaintenanceRequest>> {
    let requests = sqlx::query_as::<_, (SwitchId, sqlx::types::Json<SwitchMaintenanceRequest>)>(
        "SELECT id, switch_maintenance_requested || jsonb_build_object('action_id', (SELECT id FROM cm_actions WHERE switch_id = switches.id AND request_key = switches.switch_maintenance_requested->>'requested_at')) AS switch_maintenance_requested FROM switches
         WHERE id = ANY($1) AND switch_maintenance_requested IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(txn)
    .await
    .map_err(|error| DatabaseError::new("switch::find_maintenance_requests", error))?;

    Ok(requests
        .into_iter()
        .map(|(id, request)| (id, request.0))
        .collect())
}

pub async fn set_switch_maintenance_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    initiator: &str,
    operation: SwitchMaintenanceOperation,
) -> DatabaseResult<()> {
    let req = SwitchMaintenanceRequest {
        action_id: None,
        requested_at: Utc::now(),
        initiator: initiator.to_string(),
        operation,
    };
    crate::cm_action::set_maintenance(txn, crate::cm_action::Target::Switch(&switch_id), &req).await
}

/// Clears only the maintenance request that the controller completed.
/// A missing switch or a different pending request returns `NotApplied`.
pub async fn clear_switch_maintenance_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    request: &SwitchMaintenanceRequest,
) -> DatabaseResult<crate::ConditionalWrite<(), crate::MaintenanceRequestNotCurrent>> {
    crate::cm_action::clear_maintenance(
        txn,
        crate::cm_action::Target::Switch(&switch_id),
        request,
        request.action_id,
    )
    .await
}

/// Sets firmware_upgrade_status on the switch. Call from any state machine or service to report
/// upgrade progress. WaitFirmwareUpdateCompletion reads this: Completed → Ready, Failed → Error.
pub async fn update_firmware_upgrade_status(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    status: Option<&RackFirmwareUpgradeStatus>,
) -> DatabaseResult<()> {
    let query = "UPDATE switches SET firmware_upgrade_status = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, SwitchId>(query)
        .bind(status.map(|s| sqlx::types::Json(s.clone())))
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("update_firmware_upgrade_status", e))?;
    Ok(())
}

pub async fn update_nvos_update_status(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    status: Option<&model::switch::SwitchNvosUpdateStatus>,
) -> DatabaseResult<()> {
    let query = "UPDATE switches SET nvos_update_status = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, SwitchId>(query)
        .bind(status.map(|s| sqlx::types::Json(s.clone())))
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("update_nvos_update_status", e))?;
    Ok(())
}

pub async fn update_fabric_manager_status(
    txn: &mut PgConnection,
    switch_id: SwitchId,
    status: Option<&FabricManagerStatus>,
) -> DatabaseResult<()> {
    let query = "UPDATE switches SET fabric_manager_status = $1 WHERE id = $2 RETURNING id";
    sqlx::query_as::<_, SwitchId>(query)
        .bind(status.cloned().map(sqlx::types::Json))
        .bind(switch_id)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::new("update_fabric_manager_status", e))?;
    Ok(())
}

/// Records one rack-scoped NVLink domain observation on every active switch.
///
/// Repeated observations are idempotent. Soft-deleted switches retain their
/// previous value. Returns the active switches whose stored value changed.
pub async fn update_nvlink_domain_uuid_for_rack(
    txn: &mut PgConnection,
    rack_id: &RackId,
    nvlink_domain_uuid: NvLinkDomainId,
) -> DatabaseResult<Vec<SwitchId>> {
    sqlx::query_scalar(
        r#"
        UPDATE switches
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

/// Racks in `expected` with a live switch whose `nvlink_domain_uuid` is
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
        SELECT DISTINCT s.rack_id
        FROM switches s
        JOIN UNNEST($1::text[], $2::uuid[]) AS r(rack_id, nvlink_domain_uuid)
          ON s.rack_id = r.rack_id
        WHERE s.deleted IS NULL
          AND s.nvlink_domain_uuid IS DISTINCT FROM r.nvlink_domain_uuid
        "#,
    )
    .bind(rack_ids)
    .bind(domain_uuids)
    .fetch_all(db)
    .await
    .map_err(|error| DatabaseError::new("find_racks_with_stale_nvlink_domain_uuid", error))
}

pub async fn update_slot_and_tray(
    txn: &mut PgConnection,
    switch_id: &SwitchId,
    slot_number: Option<i32>,
    tray_index: Option<i32>,
) -> DatabaseResult<()> {
    sqlx::query("UPDATE switches SET slot_number = $1, tray_index = $2 WHERE id = $3")
        .bind(slot_number)
        .bind(tray_index)
        .bind(switch_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("update_slot_and_tray", e))?;
    Ok(())
}

pub async fn set_primary_switch_for_rack(
    txn: &mut PgConnection,
    rack_id: &RackId,
    primary_switch_id: &SwitchId,
) -> DatabaseResult<()> {
    sqlx::query("UPDATE switches SET is_primary = (id = $1) WHERE rack_id = $2")
        .bind(primary_switch_id)
        .bind(rack_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("set_primary_switch_for_rack", e))?;
    Ok(())
}

pub async fn mark_as_deleted<'a>(
    switch: &'a mut Switch,
    txn: &mut PgConnection,
) -> DatabaseResult<&'a mut Switch> {
    let now = Utc::now();
    switch.deleted = Some(now);

    sqlx::query("UPDATE switches SET deleted = $1 WHERE id = $2")
        .bind(now)
        .bind(switch.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("mark_as_deleted", e))?;

    Ok(switch)
}

pub async fn final_delete(switch_id: SwitchId, txn: &mut PgConnection) -> DatabaseResult<SwitchId> {
    let query = sqlx::query_as::<_, SwitchId>("DELETE FROM switches WHERE id = $1 RETURNING id");

    let switch: SwitchId = query
        .bind(switch_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::new("final_delete", e))?;
    crate::firmware_baseline::delete_assignments(
        txn,
        &FirmwareBaselineScope::Device(DeviceId::Switch(switch)),
    )
    .await?;

    Ok(switch)
}

pub async fn update(switch: &Switch, txn: &mut PgConnection) -> Result<Switch, DatabaseError> {
    sqlx::query("UPDATE switches SET status = $1 WHERE id = $2")
        .bind(sqlx::types::Json(&switch.status))
        .bind(switch.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::new("update", e))?;

    Ok(switch.clone())
}

/// Locks the active switches in a rack in ID order until the transaction ends.
///
/// Returns the locked IDs so callers can revalidate the complete observed set
/// and pending lifecycle requests before writing rack-scoped metadata.
pub async fn lock_ids_for_rack(
    txn: &mut PgConnection,
    rack_id: &RackId,
) -> DatabaseResult<Vec<SwitchId>> {
    sqlx::query_scalar(
        "SELECT id FROM switches WHERE rack_id = $1 AND deleted IS NULL ORDER BY id FOR UPDATE",
    )
    .bind(rack_id)
    .fetch_all(txn)
    .await
    .map_err(|error| DatabaseError::new("switch::lock_ids_for_rack", error))
}

/// Publishes a primary observation only for the exact observed rack members.
///
/// Returns `false` when membership changed or a member is no longer active.
/// The caller must roll back its transaction on `false`. Members arriving after
/// this statement's snapshot are untouched and require another observation.
pub async fn set_primary_switch_for_observed_ids(
    txn: &mut PgConnection,
    rack_id: &RackId,
    observed_ids: &[SwitchId],
    primary_id: &SwitchId,
) -> DatabaseResult<bool> {
    if !observed_ids.contains(primary_id) {
        return Err(DatabaseError::InvalidArgument(
            "observed primary is outside the observed switch set".to_string(),
        ));
    }
    let updated: Vec<SwitchId> = sqlx::query_scalar(
        "UPDATE switches SET is_primary = (id = $3)
         WHERE rack_id = $1 AND deleted IS NULL AND id = ANY($2)
           AND NOT EXISTS (
             SELECT 1 FROM switches current
             WHERE current.rack_id = $1 AND current.deleted IS NULL
               AND NOT (current.id = ANY($2))
           ) RETURNING id",
    )
    .bind(rack_id)
    .bind(observed_ids)
    .bind(primary_id)
    .fetch_all(txn)
    .await
    .map_err(|error| DatabaseError::new("switch::set_primary_switch_for_observed_ids", error))?;
    Ok(updated.len() == observed_ids.len())
}

/// Resolve SwitchIds to BMC IPs via the FK path:
///   switches.bmc_mac_address -> expected_switches.bmc_mac_address
///   -> machine_interfaces -> machine_interface_addresses (underlay) -> IP
pub async fn find_bmc_ips_by_switch_ids(
    db: impl crate::db_read::DbReader<'_>,
    switch_ids: &[SwitchId],
) -> DatabaseResult<Vec<(SwitchId, IpAddr)>> {
    let sql = r#"
        SELECT
            s.id,
            mia.address
        FROM switches s
        JOIN expected_switches es ON es.bmc_mac_address = s.bmc_mac_address
        JOIN machine_interfaces mi ON mi.mac_address = es.bmc_mac_address
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        JOIN network_segments ns ON ns.id = mi.segment_id
        WHERE s.id = ANY($1)
          AND ns.network_segment_type = 'underlay'
    "#;

    sqlx::query_as(sql)
        .bind(switch_ids)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_bmc_ips_by_switch_ids", err))
}

/// Resolve the switch that owns a BMC MAC, for the operator force-converge
/// escape hatch (the switch analogue of
/// [`crate::machine_topology::find_machine_id_by_bmc_mac`]). A switch records
/// its BMC MAC directly on its row and a MAC uniquely names one BMC device, so
/// this is an exact lookup. Returns `None` when no live switch carries that MAC
/// (e.g. it belongs to a machine or power-shelf BMC, or to no known device).
pub async fn find_switch_id_by_bmc_mac(
    conn: impl DbReader<'_>,
    mac_address: MacAddress,
) -> DatabaseResult<Option<SwitchId>> {
    let query = r#"
        SELECT id
        FROM switches
        WHERE bmc_mac_address = $1::macaddr
            AND deleted IS NULL
    "#;
    sqlx::query_scalar(query)
        .bind(mac_address)
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::new("switch::find_switch_id_by_bmc_mac", e))
}

/// Record an operator force-converge request against a switch's BMC. The
/// switch state controller consumes it on its next sweep. Mirrors
/// [`crate::machine::set_bmc_credential_rotation_requested`].
pub async fn set_bmc_credential_rotation_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
) -> DatabaseResult<()> {
    let query =
        "UPDATE switches SET bmc_credential_rotation_requested = true WHERE id = $1 RETURNING id";
    sqlx::query_scalar::<_, SwitchId>(query)
        .bind(switch_id)
        .fetch_one(txn)
        .await
        .map_err(|e| match e {
            // `RETURNING id` yields no row for an unknown switch; surface a clean
            // not-found rather than a generic wrapped error.
            sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                kind: "switch",
                id: switch_id.to_string(),
            },
            e => DatabaseError::new("switch::set_bmc_credential_rotation_requested", e),
        })?;
    Ok(())
}

/// Clear a switch's force-converge request, committed with the return to
/// `Ready` once a forced tick settles. Mirrors
/// [`crate::machine::clear_bmc_credential_rotation_requested`].
pub async fn clear_bmc_credential_rotation_requested(
    txn: &mut PgConnection,
    switch_id: SwitchId,
) -> DatabaseResult<()> {
    let query =
        "UPDATE switches SET bmc_credential_rotation_requested = false WHERE id = $1 RETURNING id";
    sqlx::query_scalar::<_, SwitchId>(query)
        .bind(switch_id)
        .fetch_one(txn)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                kind: "switch",
                id: switch_id.to_string(),
            },
            e => DatabaseError::new("switch::clear_bmc_credential_rotation_requested", e),
        })?;
    Ok(())
}

/// Full endpoint info for a switch: BMC MAC/IP and optionally NVOS MAC/IP.
///
/// NVOS fields are nullable because `nvos_interfaces` may not be set on a legacy
/// expected switch, or the corresponding `machine_interfaces` / addresses may
/// not exist yet.
#[derive(Debug, sqlx::FromRow)]
pub struct SwitchEndpointRow {
    pub switch_id: SwitchId,
    pub bmc_mac: MacAddress,
    pub bmc_ip: IpAddr,
    pub nvos_mac: Option<MacAddress>,
    pub nvos_ip: Option<IpAddr>,
    /// `machine_interfaces.hostname` plus domain for the NVOS interface (TLS SNI).
    pub nvos_hostname: Option<String>,
}

/// One discovered NVOS management interface associated with a switch.
/// The address is absent when the interface has not received an IP yet.
#[derive(Debug, sqlx::FromRow)]
pub struct SwitchNvosEndpointRow {
    pub switch_id: SwitchId,
    pub nvos_mac: MacAddress,
    pub nvos_ip: Option<IpAddr>,
    /// Whether this NVOS port is the operator-declared primary (eth0).
    pub is_primary: bool,
}

/// Persisted switch identity and its selected NVOS certificate endpoint.
///
/// Each switch produces one row. Nullable fields preserve switches with incomplete
/// inventory so the caller can report the missing data.
///
/// # Examples
///
/// ```no_run
/// # use carbide_uuid::rack::RackId;
/// # async fn load(pool: &sqlx::PgPool, rack_id: &RackId) -> Result<(), db::DatabaseError> {
/// let rows =
///     db::switch::find_switch_certificate_endpoint_candidates_by_rack_id(pool, rack_id).await?;
/// for row in rows {
///     println!("{}: {:?}", row.switch_id, row.nvos_ip);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, sqlx::FromRow)]
pub struct SwitchCertificateEndpointCandidateRow {
    /// Persisted switch identifier.
    pub switch_id: SwitchId,

    /// BMC MAC used as the persisted switch identity.
    pub bmc_mac: Option<MacAddress>,

    /// NVOS management interface MAC, when inventory contains one.
    pub nvos_mac: Option<MacAddress>,

    /// NVOS management address, when the interface has one.
    pub nvos_ip: Option<IpAddr>,

    /// Fully qualified NVOS hostname used for TLS SNI, when configured.
    pub nvos_hostname: Option<String>,
}

/// Ready switch endpoint selected for NMX-C rack-level operations.
#[derive(Debug, sqlx::FromRow)]
pub struct ReadyControlPlaneSwitchEndpointRow {
    pub switch_id: SwitchId,
    pub rack_id: RackId,
    pub rack_profile_id: Option<RackProfileId>,
    /// Whether the rack controller recorded this switch as the rack's NMX-C host.
    pub is_primary: bool,
    pub nvos_ip: IpAddr,
}

/// Resolve SwitchIds to full endpoint info (BMC + NVOS MAC/IP).
///
/// Selects the operator-declared primary port, even when it has no address.
/// Within that port, prefers IPv4, then the lowest segment ID and address. NVOS LEFT JOINs
/// preserve switches without usable NVOS data with nullable MAC/IP fields.
/// BMC resolution still requires an underlay address.
///
/// Path:
///   switches.bmc_mac_address -> expected_switches.bmc_mac_address (BMC MAC)
///   -> machine_interfaces (by bmc_mac) -> machine_interface_addresses (underlay) -> BMC IP
///   -> expected_switch_nvos_interfaces (NVOS MAC and primary flag)
///   -> machine_interfaces (by nvos_mac) -> machine_interface_addresses -> NVOS IP
pub async fn find_switch_endpoints_by_ids(
    db: impl crate::db_read::DbReader<'_>,
    switch_ids: &[SwitchId],
) -> DatabaseResult<Vec<SwitchEndpointRow>> {
    let sql = format!(
        r#"
        SELECT DISTINCT ON (s.id)
            s.id                 AS switch_id,
            es.bmc_mac_address   AS bmc_mac,
            bmc_mia.address      AS bmc_ip,
            nvos_mi.mac_address  AS nvos_mac,
            nvos_mia.address     AS nvos_ip,
            CASE
                WHEN nvos_d.name IS NOT NULL AND nvos_d.name <> '' THEN
                    nvos_mi.hostname || '.' || nvos_d.name
                ELSE nvos_mi.hostname
            END                  AS nvos_hostname
        FROM switches s
        JOIN expected_switches es
            ON es.bmc_mac_address = s.bmc_mac_address
        JOIN machine_interfaces bmc_mi
            ON bmc_mi.mac_address = es.bmc_mac_address
        JOIN machine_interface_addresses bmc_mia
            ON bmc_mia.interface_id = bmc_mi.id
        JOIN network_segments bmc_ns
            ON bmc_ns.id = bmc_mi.segment_id
        LEFT JOIN expected_switch_nvos_interfaces nvos_esi
            ON nvos_esi.bmc_mac_address = es.bmc_mac_address
        LEFT JOIN machine_interfaces nvos_mi
            ON nvos_mi.mac_address = nvos_esi.mac_address
        LEFT JOIN machine_interface_addresses nvos_mia
            ON nvos_mia.interface_id = nvos_mi.id
        LEFT JOIN domains nvos_d
            ON nvos_d.id = nvos_mi.domain_id
        WHERE s.id = ANY($1)
          AND bmc_ns.network_segment_type = 'underlay'
        ORDER BY s.id, {NVOS_ENDPOINT_ORDER}
    "#
    );

    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(switch_ids)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_switch_endpoints_by_ids", err))
}

/// Resolves switch IDs to their discovered NVOS management interfaces.
///
/// Only interfaces whose MAC is declared in expected-switch inventory are
/// included, even when no IP address has been assigned yet. If a MAC exists on
/// multiple network segments, one address per family is selected
/// deterministically. Rows are ordered for API consumers.
pub async fn find_switch_nvos_endpoints_by_ids(
    db: impl crate::db_read::DbReader<'_>,
    switch_ids: &[SwitchId],
) -> DatabaseResult<Vec<SwitchNvosEndpointRow>> {
    let sql = r#"
        SELECT DISTINCT ON (
            s.id,
            nvos_esi.mac_address,
            family(nvos_mia.address)
        )
            s.id                 AS switch_id,
            nvos_esi.mac_address AS nvos_mac,
            nvos_mia.address     AS nvos_ip,
            nvos_esi.is_primary  AS is_primary
        FROM switches s
        JOIN expected_switches es
            ON es.bmc_mac_address = s.bmc_mac_address
        JOIN expected_switch_nvos_interfaces nvos_esi
            ON nvos_esi.bmc_mac_address = es.bmc_mac_address
        JOIN machine_interfaces nvos_mi
            ON nvos_mi.mac_address = nvos_esi.mac_address
        LEFT JOIN machine_interface_addresses nvos_mia
            ON nvos_mia.interface_id = nvos_mi.id
        WHERE s.id = ANY($1)
        ORDER BY
            s.id,
            nvos_esi.mac_address NULLS LAST,
            family(nvos_mia.address) NULLS LAST,
            nvos_mi.segment_id,
            nvos_mia.address NULLS LAST
    "#;

    sqlx::query_as(sql)
        .bind(switch_ids)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_switch_nvos_endpoints_by_ids", err))
}

/// Resolves each non-deleted switch in a rack to one NVOS certificate endpoint.
///
/// Uses the same NVOS selection as [`find_switch_endpoints_by_ids`]. Each switch
/// appears once, with nullable fields when its persisted identity or NVOS data
/// is incomplete. BMC interface and address data are not required. Rows are
/// ordered by switch ID.
///
/// # Errors
///
/// Returns [`DatabaseError`] when the database query fails.
pub async fn find_switch_certificate_endpoint_candidates_by_rack_id(
    db: impl crate::db_read::DbReader<'_>,
    rack_id: &RackId,
) -> DatabaseResult<Vec<SwitchCertificateEndpointCandidateRow>> {
    let sql = format!(
        r#"
        SELECT DISTINCT ON (s.id)
            s.id                 AS switch_id,
            s.bmc_mac_address    AS bmc_mac,
            nvos_mi.mac_address  AS nvos_mac,
            nvos_mia.address     AS nvos_ip,
            CASE
                WHEN nvos_d.name IS NOT NULL AND nvos_d.name <> '' THEN
                    nvos_mi.hostname || '.' || nvos_d.name
                ELSE nvos_mi.hostname
            END                  AS nvos_hostname
        FROM switches s
        LEFT JOIN expected_switches es
            ON es.bmc_mac_address = s.bmc_mac_address
        LEFT JOIN expected_switch_nvos_interfaces nvos_esi
            ON nvos_esi.bmc_mac_address = es.bmc_mac_address
        LEFT JOIN machine_interfaces nvos_mi
            ON nvos_mi.mac_address = nvos_esi.mac_address
        LEFT JOIN machine_interface_addresses nvos_mia
            ON nvos_mia.interface_id = nvos_mi.id
        LEFT JOIN domains nvos_d
            ON nvos_d.id = nvos_mi.domain_id
        WHERE s.rack_id = $1
          AND s.deleted IS NULL
        ORDER BY s.id, {NVOS_ENDPOINT_ORDER}
    "#
    );

    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(rack_id)
        .fetch_all(db)
        .await
        .map_err(|err| {
            DatabaseError::new(
                "switch::find_switch_certificate_endpoint_candidates_by_rack_id",
                err,
            )
        })
}

/// Endpoint info for a pre-ingestion switch, resolved by BMC MAC without a
/// `switches` row.
///
/// Same shape as [`SwitchEndpointRow`] minus `switch_id`, which does not exist
/// before ingestion. NVOS fields stay nullable for the same reasons.
#[derive(Debug, sqlx::FromRow)]
pub struct PreIngestionSwitchEndpointRow {
    pub bmc_mac: MacAddress,
    pub bmc_ip: IpAddr,
    pub nvos_mac: Option<MacAddress>,
    pub nvos_ip: Option<IpAddr>,
    /// `machine_interfaces.hostname` plus domain for the NVOS interface (TLS SNI).
    pub nvos_hostname: Option<String>,
}

/// Resolve BMC MACs to full endpoint info (BMC + NVOS MAC/IP) for switches that
/// may not be ingested yet.
///
/// Identical joins to [`find_switch_endpoints_by_ids`] but anchored on
/// `expected_switches.bmc_mac_address` instead of a `switches` row, so it works
/// before ingestion creates the switch. `DISTINCT ON (es.bmc_mac_address)`
/// collapses duplicate address rows; NVOS LEFT JOINs keep switches without NVOS
/// info (caller reports those as unresolved).
pub async fn find_switch_endpoints_by_bmc_macs(
    db: impl crate::db_read::DbReader<'_>,
    bmc_macs: &[MacAddress],
) -> DatabaseResult<Vec<PreIngestionSwitchEndpointRow>> {
    let sql = format!(
        r#"
        SELECT DISTINCT ON (es.bmc_mac_address)
            es.bmc_mac_address   AS bmc_mac,
            bmc_mia.address      AS bmc_ip,
            nvos_mi.mac_address  AS nvos_mac,
            nvos_mia.address     AS nvos_ip,
            CASE
                WHEN nvos_d.name IS NOT NULL AND nvos_d.name <> '' THEN
                    nvos_mi.hostname || '.' || nvos_d.name
                ELSE nvos_mi.hostname
            END                  AS nvos_hostname
        FROM expected_switches es
        JOIN machine_interfaces bmc_mi
            ON bmc_mi.mac_address = es.bmc_mac_address
        JOIN machine_interface_addresses bmc_mia
            ON bmc_mia.interface_id = bmc_mi.id
        JOIN network_segments bmc_ns
            ON bmc_ns.id = bmc_mi.segment_id
        LEFT JOIN expected_switch_nvos_interfaces nvos_esi
            ON nvos_esi.bmc_mac_address = es.bmc_mac_address
        LEFT JOIN machine_interfaces nvos_mi
            ON nvos_mi.mac_address = nvos_esi.mac_address
        LEFT JOIN machine_interface_addresses nvos_mia
            ON nvos_mia.interface_id = nvos_mi.id
        LEFT JOIN domains nvos_d
            ON nvos_d.id = nvos_mi.domain_id
        WHERE es.bmc_mac_address = ANY($1)
          AND bmc_ns.network_segment_type = 'underlay'
        ORDER BY es.bmc_mac_address, {NVOS_ENDPOINT_ORDER}
    "#
    );

    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(bmc_macs)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_switch_endpoints_by_bmc_macs", err))
}

/// Resolve one ready Fabric Manager control-plane switch endpoint per rack.
///
/// When several switches in a rack match, the primary switch is preferred,
/// then the lowest switch ID. Uses the same primary-first NVOS selection as
/// [`find_switch_endpoints_by_ids`] for each switch. A switch whose selected
/// port has no address is excluded before the rack-level choice, allowing an
/// addressed peer switch to supply the rack endpoint.
pub async fn find_ready_control_plane_configured_switch_endpoints(
    conn: impl DbReader<'_>,
) -> DatabaseResult<Vec<ReadyControlPlaneSwitchEndpointRow>> {
    // First pick one primary-first endpoint row per switch. Filter switches
    // whose selected row is unaddressed, then choose the preferred switch per
    // rack. Keeping these two choices separate prevents an unaddressed switch
    // from hiding an addressed peer in the same rack.
    let sql = format!(
        r#"
        WITH switch_endpoints AS ({candidates})
        SELECT DISTINCT ON (rack_id)
            switch_id, rack_id, rack_profile_id, is_primary, nvos_ip
        FROM switch_endpoints
        WHERE nvos_ip IS NOT NULL
        ORDER BY rack_id, is_primary DESC, switch_id
    "#,
        candidates = ready_control_plane_switch_endpoint_candidates("s.rack_id IS NOT NULL"),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(SWITCH_CONTROLLER_STATE_READY)
        .bind(FabricManagerState::Ok.as_str())
        .bind(CONTROL_PLANE_STATE_CONFIGURED)
        .fetch_all(conn)
        .await
        .map_err(|err| {
            DatabaseError::new(
                "switch::find_ready_control_plane_configured_switch_endpoints",
                err,
            )
        })
}

/// Every ready Fabric Manager control-plane switch endpoint among `switch_ids`.
///
/// Applies the readiness filter and primary-first NVOS port selection of
/// [`find_ready_control_plane_configured_switch_endpoints`], but keeps each
/// qualifying switch so a caller scoping an NVLink Domain can pick among its
/// declared switches. Switches whose selected port has no address are excluded.
/// Rows are ordered primary first, then by switch ID, so the first row within
/// any subset is that subset's preferred endpoint.
pub async fn find_ready_control_plane_configured_switch_endpoints_by_ids(
    conn: impl DbReader<'_>,
    switch_ids: &[SwitchId],
) -> DatabaseResult<Vec<ReadyControlPlaneSwitchEndpointRow>> {
    let sql = format!(
        r#"
        WITH switch_endpoints AS ({candidates})
        SELECT switch_id, rack_id, rack_profile_id, is_primary, nvos_ip
        FROM switch_endpoints
        WHERE nvos_ip IS NOT NULL
        ORDER BY is_primary DESC, switch_id
    "#,
        candidates = ready_control_plane_switch_endpoint_candidates(
            "s.rack_id IS NOT NULL AND s.id = ANY($4)"
        ),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(SWITCH_CONTROLLER_STATE_READY)
        .bind(FabricManagerState::Ok.as_str())
        .bind(CONTROL_PLANE_STATE_CONFIGURED)
        .bind(switch_ids)
        .fetch_all(conn)
        .await
        .map_err(|err| {
            DatabaseError::new(
                "switch::find_ready_control_plane_configured_switch_endpoints_by_ids",
                err,
            )
        })
}

/// One primary-first NVOS endpoint row per ready, control-plane-configured
/// switch. Binds `$1` = controller state, `$2` = fabric manager state and
/// `$3` = control-plane addition info; `extra_filter` is ANDed into the WHERE
/// clause and may bind further parameters from `$4`.
fn ready_control_plane_switch_endpoint_candidates(extra_filter: &str) -> String {
    format!(
        r#"
            SELECT DISTINCT ON (s.id)
                s.id               AS switch_id,
                s.rack_id          AS rack_id,
                r.rack_profile_id  AS rack_profile_id,
                s.is_primary       AS is_primary,
                nvos_mia.address   AS nvos_ip
            FROM switches s
            LEFT JOIN racks r
                ON r.id = s.rack_id
            JOIN expected_switches es
                ON es.bmc_mac_address = s.bmc_mac_address
            LEFT JOIN expected_switch_nvos_interfaces nvos_esi
                ON nvos_esi.bmc_mac_address = es.bmc_mac_address
            LEFT JOIN machine_interfaces nvos_mi
                ON nvos_mi.mac_address = nvos_esi.mac_address
            LEFT JOIN machine_interface_addresses nvos_mia
                ON nvos_mia.interface_id = nvos_mi.id
            WHERE s.deleted IS NULL
              AND s.controller_state->>'state' = $1
              AND s.fabric_manager_status->>'fabric_manager_state' = $2
              AND s.fabric_manager_status->>'addition_info' = $3
              AND ({extra_filter})
            ORDER BY s.id, {NVOS_ENDPOINT_ORDER}
        "#
    )
}

pub async fn update_metadata(
    txn: &mut PgConnection,
    switch_id: &SwitchId,
    expected_version: ConfigVersion,
    metadata: Metadata,
) -> Result<(), DatabaseError> {
    let next_version = expected_version.increment();

    let query = "UPDATE switches SET
            version=$1,
            name=$2, description=$3, labels=$4::jsonb
            WHERE id=$5 AND version=$6
            RETURNING id";

    let query_result: Result<(SwitchId,), _> = sqlx::query_as(query)
        .bind(next_version)
        .bind(&metadata.name)
        .bind(&metadata.description)
        .bind(sqlx::types::Json(&metadata.labels))
        .bind(switch_id)
        .bind(expected_version)
        .fetch_one(txn)
        .await;

    match query_result {
        Ok((_id,)) => Ok(()),
        Err(e) => Err(match e {
            sqlx::Error::RowNotFound => {
                DatabaseError::ConcurrentModificationError("switch", expected_version.to_string())
            }
            e => DatabaseError::query(query, e),
        }),
    }
}

/// A switch resolved by its BMC MAC address, along with the rack it belongs
/// to. Used by the Component Manager state controller wrapper to build a
/// rack-level `MaintenanceScope` for the switches it's been asked to act on.
#[derive(Debug, sqlx::FromRow)]
pub struct SwitchIdByBmcMac {
    pub bmc_mac_address: MacAddress,
    pub id: SwitchId,
    pub rack_id: Option<RackId>,
}

/// Resolve BMC MAC addresses to `SwitchId`s + `rack_id`s.
pub async fn find_ids_by_bmc_macs(
    db: impl crate::db_read::DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<SwitchIdByBmcMac>> {
    let sql = r#"
        SELECT s.bmc_mac_address, s.id, s.rack_id
        FROM switches s
        WHERE s.bmc_mac_address = ANY($1)
    "#;

    sqlx::query_as(sql)
        .bind(macs)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_ids_by_bmc_macs", err))
}

/// RMS identity for a switch, including rack profile context for node descriptor
/// construction.
#[derive(Debug, sqlx::FromRow)]
pub struct SwitchRmsIdentity {
    pub id: String,
    pub bmc_mac_address: MacAddress,
    pub rack_id: Option<RackId>,
    pub rack_profile_id: Option<RackProfileId>,
}

/// Look up RMS identities and rack profile context for switches by their BMC
/// MAC addresses.
pub async fn find_rms_identities_by_macs(
    db: impl crate::db_read::DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<SwitchRmsIdentity>> {
    let sql = r#"
        SELECT
            s.id::text,
            s.bmc_mac_address,
            s.rack_id,
            r.rack_profile_id
        FROM switches s
        LEFT JOIN racks r ON r.id = s.rack_id
        WHERE s.bmc_mac_address = ANY($1)
    "#;

    sqlx::query_as(sql)
        .bind(macs)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::new("switch::find_rms_identities_by_macs", err))
}

pub async fn insert_health_report(
    txn: &mut PgConnection,
    switch_id: &SwitchId,
    mode: HealthReportApplyMode,
    health_report: &HealthReport,
) -> Result<(), DatabaseError> {
    crate::health_report::insert_health_report(txn, "switches", switch_id, mode, health_report)
        .await
}

/// A switch the reachability monitor should probe: ready, not deleted, with its
/// rack and whether it is the rack's primary (NMX-hosting) switch.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SwitchReachabilityTargetRow {
    pub switch_id: SwitchId,
    pub rack_id: Option<RackId>,
    pub is_primary: bool,
}

/// Lists the switches in the `ready` controller state. Switches in other
/// states are being configured, decommissioned, or repaired and may be
/// legitimately unreachable, so the reachability monitor does not probe them.
pub async fn find_reachability_targets(
    db: impl DbReader<'_>,
) -> Result<Vec<SwitchReachabilityTargetRow>, DatabaseError> {
    sqlx::query_as(
        r#"
        SELECT id AS switch_id, rack_id, is_primary
        FROM switches
        WHERE deleted IS NULL
          AND controller_state->>'state' = $1
        ORDER BY id
        "#,
    )
    .bind(model::switch::SWITCH_CONTROLLER_STATE_READY)
    .fetch_all(db)
    .await
    .map_err(|e| DatabaseError::new("switch::find_reachability_targets", e))
}

/// Returns the merge-mode health report stored under `source` for every
/// non-deleted switch that has one.
pub async fn find_health_reports_by_merge_source(
    db: impl DbReader<'_>,
    source: &str,
) -> Result<Vec<(SwitchId, HealthReport)>, DatabaseError> {
    let rows: Vec<(SwitchId, sqlx::types::Json<HealthReport>)> = sqlx::query_as(
        r#"
        SELECT id, health_reports->'merges'->$1
        FROM switches
        WHERE deleted IS NULL
          AND coalesce(health_reports, '{"merges": {}}'::jsonb)->'merges' ? $1
        "#,
    )
    .bind(source)
    .fetch_all(db)
    .await
    .map_err(|e| DatabaseError::new("switch::find_health_reports_by_merge_source", e))?;
    Ok(rows
        .into_iter()
        .map(|(id, report)| (id, report.0))
        .collect())
}

pub async fn remove_health_report(
    txn: &mut PgConnection,
    switch_id: &SwitchId,
    mode: HealthReportApplyMode,
    source: &str,
) -> Result<(), DatabaseError> {
    crate::health_report::remove_health_report(txn, "switches", switch_id, mode, source).await
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_uuid::machine::MachineInterfaceId;
    use carbide_uuid::network::NetworkSegmentId;
    use carbide_uuid::rack::{RackId, RackProfileId};
    use carbide_uuid::switch::{SwitchIdSource, SwitchType};
    use model::address_selection_strategy::AddressSelectionStrategy;
    use model::allocation_type::AllocationType;
    use model::rack::RackConfig;
    use model::switch::{
        CONTROL_PLANE_STATE_CONFIGURED, FabricManagerState, FabricManagerStatus, NewSwitch,
        SwitchConfig, SwitchControllerState, switch_id,
    };

    use super::*;
    use crate::TransactionVending as _;
    use crate::test_support::switch::create_seeded_discovered;

    async fn replace_expected_nvos_macs(
        txn: &mut crate::Transaction<'_>,
        bmc_mac: MacAddress,
        macs: &[MacAddress],
    ) -> DatabaseResult<()> {
        let mut expected = crate::expected_switch::find_by_bmc_mac_address(&mut *txn, bmc_mac)
            .await?
            .expect("seeded expected switch");
        let retained_primary = expected
            .primary_nvos_mac_address()
            .filter(|mac| macs.contains(mac));
        expected.nvos_interfaces = macs
            .iter()
            .enumerate()
            .map(
                |(index, mac_address)| model::expected_switch::ExpectedNvosInterface {
                    mac_address: *mac_address,
                    is_primary: retained_primary
                        .map_or(index == 0, |primary| primary == *mac_address),
                },
            )
            .collect();
        crate::expected_switch::update(txn, &expected).await
    }

    #[crate::sqlx_test]
    async fn single_nvos_endpoint_queries_agree(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // `lower_mac` is the seeded operator-declared primary port; `higher_mac`
        // is a non-primary port. Because `(NOT is_primary)` is the top ordering
        // key, the primary port is always the resolved endpoint -- the remaining
        // address/family/segment tiebreaks only choose among the primary port's
        // own addresses and never fall back to the non-primary port.
        let lower_mac: MacAddress = "44:44:33:33:01:00".parse()?;
        let higher_mac: MacAddress = "ff:ff:ff:ff:ff:fe".parse()?;
        let v4 = "192.0.2.20";
        let v6 = "2001:db8::20";
        let lower_segment: NetworkSegmentId = "00000000-0000-0000-0000-000000000010".parse()?;
        let higher_segment: NetworkSegmentId = "00000000-0000-0000-0000-000000000020".parse()?;
        let rack_id = RackId::new("endpoint-agreement");

        let lower_v4 = (Some(lower_mac), Some(v4));
        let lower_v6 = (Some(lower_mac), Some(v6));
        // The primary wins even when it has no address and the non-primary does.
        let primary_unaddressed: (Option<MacAddress>, Option<&str>) = (Some(lower_mac), None);
        // An undiscovered primary resolves to no endpoint rather than falling
        // back to the addressed non-primary port.
        let primary_undiscovered: (Option<MacAddress>, Option<&str>) = (None, None);

        let cases: [(_, Option<&[&str]>, _, _, _); 7] = [
            ("two ports", Some(&[v4]), true, false, lower_v4),
            ("MAC before family", Some(&[v6]), true, false, lower_v6),
            ("dual stack", Some(&[v6, v4]), true, false, lower_v4),
            ("unaddressed", Some(&[]), true, false, primary_unaddressed),
            ("undiscovered", None, true, false, primary_undiscovered),
            ("segment before address", Some(&[v4]), true, true, lower_v4),
            ("unresolved", Some(&[]), false, false, primary_unaddressed),
        ];

        for (name, lower_addresses, higher_addressed, multiple_segments, expected) in cases {
            let mut txn = pool.txn_begin().await?;
            let switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
            let bmc_mac = switch.bmc_mac_address.expect("seeded BMC MAC");

            crate::rack::create(txn.as_mut(), &rack_id, None, &RackConfig::default(), None).await?;

            replace_expected_nvos_macs(&mut txn, bmc_mac, &[higher_mac, lower_mac]).await?;

            sqlx::query(
                "UPDATE switches SET rack_id = $1, controller_state = $2,
                fabric_manager_status = $3 WHERE id = $4",
            )
            .bind(&rack_id)
            .bind(sqlx::types::Json(SwitchControllerState::Ready))
            .bind(sqlx::types::Json(FabricManagerStatus {
                fabric_manager_state: FabricManagerState::Ok,
                addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
                reason: None,
                error_message: None,
            }))
            .bind(switch.id)
            .execute(txn.as_mut())
            .await?;

            sqlx::query(
                "DELETE FROM machine_interface_addresses WHERE interface_id IN
                (SELECT id FROM machine_interfaces WHERE mac_address = $1)",
            )
            .bind(lower_mac)
            .execute(txn.as_mut())
            .await?;

            sqlx::query("DELETE FROM machine_interfaces WHERE mac_address = $1")
                .bind(lower_mac)
                .execute(txn.as_mut())
                .await?;

            for segment in [lower_segment, higher_segment] {
                sqlx::query(
                    "INSERT INTO network_segments (id, name, version, network_segment_type)
                    VALUES ($1, $2, 'V1-T0', 'admin')",
                )
                .bind(segment)
                .bind(segment.to_string())
                .execute(txn.as_mut())
                .await?;
            }

            let higher_addresses: &[&str] = if higher_addressed {
                &["192.0.2.10"]
            } else {
                &[]
            };

            let other_segment_addresses = multiple_segments.then_some(&["192.0.2.1"][..]);

            for (mac, segment, addresses) in [
                (lower_mac, lower_segment, lower_addresses),
                (higher_mac, lower_segment, Some(higher_addresses)),
                (lower_mac, higher_segment, other_segment_addresses),
            ] {
                let Some(addresses) = addresses else {
                    continue;
                };

                let interface_id: MachineInterfaceId = sqlx::query_scalar(
                    "INSERT INTO machine_interfaces (segment_id, mac_address, primary_interface, hostname)
                     VALUES ($1, $2, false, 'nvos') RETURNING id",
                ).bind(segment).bind(mac).fetch_one(txn.as_mut()).await?;

                for address in addresses {
                    sqlx::query(
                        "INSERT INTO machine_interface_addresses (interface_id, address)
                        VALUES ($1, $2)",
                    )
                    .bind(interface_id)
                    .bind(address.parse::<IpAddr>()?)
                    .execute(txn.as_mut())
                    .await?;
                }
            }

            let by_id = find_switch_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;

            let by_rack =
                find_switch_certificate_endpoint_candidates_by_rack_id(txn.as_mut(), &rack_id)
                    .await?;

            let ready = find_ready_control_plane_configured_switch_endpoints(txn.as_mut()).await?;

            assert_eq!(by_id.len(), 1, "{name}");
            assert_eq!(by_rack.len(), 1, "{name}");

            let (expected_mac, expected_ip) = expected;
            let expected_ip = expected_ip.map(str::parse::<IpAddr>).transpose()?;

            assert_eq!(by_id[0].nvos_mac, expected_mac, "{name}");
            assert_eq!(by_id[0].nvos_ip, expected_ip, "{name}");
            assert_eq!(by_rack[0].nvos_mac, by_id[0].nvos_mac, "{name}");
            assert_eq!(by_rack[0].nvos_ip, by_id[0].nvos_ip, "{name}");
            assert_eq!(ready.len(), usize::from(expected_ip.is_some()), "{name}");

            if let Some(ip) = expected_ip {
                assert_eq!(ready[0].switch_id, switch.id, "{name}");
                assert_eq!(ready[0].nvos_ip, ip, "{name}");
            }

            txn.rollback().await?;
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_find_switch_nvos_endpoints_by_ids_returns_only_discovered_interfaces(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        let initial_rows = find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;
        let first_nvos_mac = initial_rows
            .first()
            .map(|row| row.nvos_mac)
            .expect("seeded NVOS MAC");
        let bmc_mac = switch.bmc_mac_address.expect("seeded BMC MAC");
        let second_nvos_mac: MacAddress = "44:44:33:33:01:01".parse()?;
        let third_nvos_mac: MacAddress = "44:44:33:33:01:02".parse()?;

        replace_expected_nvos_macs(
            &mut txn,
            bmc_mac,
            &[first_nvos_mac, second_nvos_mac, third_nvos_mac],
        )
        .await?;
        let admin_segments = crate::network_segment::admin(txn.as_mut()).await?;
        let second_interface = crate::machine_interface::create(
            txn.as_mut(),
            &admin_segments,
            &second_nvos_mac,
            false,
            AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;
        for address in &second_interface.addresses {
            assert!(
                crate::machine_interface_address::delete_by_interface_and_address(
                    txn.as_mut(),
                    second_interface.id,
                    *address,
                    AllocationType::Dhcp,
                )
                .await?
            );
        }

        let rows = find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].nvos_mac, first_nvos_mac);
        assert!(rows[0].nvos_ip.is_some());
        assert_eq!(rows[1].nvos_mac, second_nvos_mac);
        assert!(rows[1].nvos_ip.is_none());

        replace_expected_nvos_macs(&mut txn, bmc_mac, &[third_nvos_mac]).await?;
        assert!(
            find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id])
                .await?
                .is_empty()
        );
        txn.rollback().await?;

        Ok(())
    }

    /// `(NOT nvos_esi.is_primary)` is the top endpoint-ordering key, so the
    /// operator-declared primary port is the resolved endpoint even when a
    /// second, addressed port has a MAC that sorts first and would otherwise
    /// win every remaining tiebreak.
    #[crate::sqlx_test]
    async fn find_switch_endpoints_prefers_the_primary_nvos_port_over_a_lower_mac(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
        let bmc_mac = switch.bmc_mac_address.expect("seeded BMC MAC");

        // The seeded NVOS port is already the primary and has a discovered
        // address.
        let primary_mac = find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id])
            .await?
            .first()
            .map(|row| row.nvos_mac)
            .expect("seeded NVOS MAC");

        // Add a non-primary port whose MAC sorts before the primary's; the
        // reconcile keeps the existing primary flag on `primary_mac`.
        let lower_mac: MacAddress = "11:11:11:11:11:11".parse()?;
        assert!(
            lower_mac < primary_mac,
            "the second port must sort before the primary to make the test meaningful"
        );
        replace_expected_nvos_macs(&mut txn, bmc_mac, &[primary_mac, lower_mac]).await?;

        // Give the lower port a discovered address so address/family tiebreaks
        // cannot explain the result -- only `is_primary` can.
        let admin_segments = crate::network_segment::admin(txn.as_mut()).await?;
        crate::machine_interface::create(
            txn.as_mut(),
            &admin_segments,
            &lower_mac,
            false,
            AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;

        let endpoints = find_switch_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;
        assert_eq!(endpoints.len(), 1);
        assert_eq!(
            endpoints[0].nvos_mac,
            Some(primary_mac),
            "the primary port must win over the lower-MAC port"
        );

        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_find_switch_nvos_endpoints_by_ids_selects_one_address_per_family(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
        let initial_rows = find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;
        let nvos_mac = initial_rows
            .first()
            .map(|row| row.nvos_mac)
            .expect("seeded NVOS MAC");

        let underlay = crate::network_segment::find_by_name(txn.as_mut(), "UNDERLAY").await?;
        crate::machine_interface::create(
            txn.as_mut(),
            std::slice::from_ref(&underlay),
            &nvos_mac,
            false,
            AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;

        let rows = find_switch_nvos_endpoints_by_ids(txn.as_mut(), &[switch.id]).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].nvos_mac, nvos_mac);
        assert!(rows[0].nvos_ip.is_some_and(|address| address.is_ipv4()));
        txn.rollback().await?;

        Ok(())
    }

    /// The switch load query must surface `bmc_info` (MAC + IP +
    /// machine-interface id) resolved from the BMC machine_interface linked
    /// back to the switch (`switch_id` + `interface_type = 'Bmc'`), regardless
    /// of network segment. A non-BMC interface on the same switch must be
    /// ignored.
    #[crate::sqlx_test]
    async fn test_find_by_populates_bmc_info(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let switch_id =
            SwitchId::from_str("sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60")?;
        // `switches.bmc_mac_address` is an FK into `expected_switches`, so seed
        // the expected switch before creating the switch.
        sqlx::query(
            "INSERT INTO expected_switches (serial_number, bmc_mac_address, bmc_username, bmc_password)
             VALUES ('SW-SN-BMC', '02:00:00:00:0b:01'::macaddr, 'admin', 'pw')",
        )
        .execute(txn.as_mut())
        .await?;
        create(
            &mut txn,
            &NewSwitch {
                id: switch_id,
                config: SwitchConfig {
                    name: "BMC info switch".to_string(),
                    enable_nmxc: false,
                    fabric_manager_config: None,
                },
                bmc_mac_address: Some("02:00:00:00:0b:01".parse()?),
                metadata: None,
                rack_id: None,
                slot_number: None,
                tray_index: None,
            },
        )
        .await?;

        // A non-underlay segment on purpose: resolution must not depend on the
        // segment type, only on the BMC link back to the switch.
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ($1, 'V1-T0', 'tenant') RETURNING id",
        )
        .bind("switch-bmc-info")
        .fetch_one(txn.as_mut())
        .await?;

        let bmc_mac = "02:00:00:00:0b:01";
        let bmc_ip: IpAddr = "10.30.40.50".parse()?;
        let bmc_interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (switch_id, association_type, segment_id, mac_address,
                  primary_interface, hostname, interface_type)
             VALUES ($1, 'Switch', $2, $3::macaddr, false, 'bmc', 'Bmc')
             RETURNING id",
        )
        .bind(switch_id)
        .bind(segment_id)
        .bind(bmc_mac)
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            bmc_interface_id,
            bmc_ip,
            AllocationType::Dhcp,
        )
        .await?;

        // An NVOS 'Data' interface on the same switch must be ignored.
        let data_interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (switch_id, association_type, segment_id, mac_address,
                  primary_interface, hostname, interface_type)
             VALUES ($1, 'Switch', $2, $3::macaddr, false, 'nvos', 'Data')
             RETURNING id",
        )
        .bind(switch_id)
        .bind(segment_id)
        .bind("02:00:00:00:0b:02")
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            data_interface_id,
            "10.30.40.51".parse::<IpAddr>()?,
            AllocationType::Dhcp,
        )
        .await?;

        let switch = find_by_id(&mut txn, &switch_id)
            .await?
            .expect("switch should exist");
        let bmc_info = switch
            .bmc_info
            .expect("switch load should populate bmc_info from the BMC interface");
        assert_eq!(bmc_info.machine_interface_id, Some(bmc_interface_id));
        assert_eq!(bmc_info.mac, Some(bmc_mac.parse()?));
        assert_eq!(bmc_info.ip, Some(bmc_ip));

        Ok(())
    }

    #[crate::sqlx_test]
    async fn rack_domain_update_is_idempotent_and_excludes_deleted_switches(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rack_id = RackId::new("rack-nvlink-domain");
        let rack_profile_id = RackProfileId::new("NVL72");
        let mut txn = pool.txn_begin().await?;

        crate::rack::create(
            txn.as_mut(),
            &rack_id,
            Some(&rack_profile_id),
            &RackConfig::default(),
            None,
        )
        .await?;

        txn.commit().await?;

        for (seed, name) in [
            (21, "rack switch 1"),
            (22, "rack switch 2"),
            (23, "deleted rack switch"),
        ] {
            let mut txn = pool.txn_begin().await?;
            let mut switch = create_seeded_discovered(&mut txn, seed, name).await?;
            sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
                .bind(&rack_id)
                .bind(switch.id)
                .execute(txn.as_mut())
                .await?;

            if seed == 23 {
                mark_as_deleted(&mut switch, txn.as_mut()).await?;
            }

            txn.commit().await?;
        }

        let first_domain: NvLinkDomainId = "11111111-1111-1111-1111-111111111111".parse()?;
        let replacement_domain: NvLinkDomainId = "33333333-3333-3333-3333-333333333333".parse()?;
        let mut txn = pool.txn_begin().await?;

        for (scenario, domain_uuid, expected_changes) in [
            ("initial observation", first_domain, 2),
            ("repeated observation", first_domain, 0),
            ("replacement observation", replacement_domain, 2),
        ] {
            let changed =
                update_nvlink_domain_uuid_for_rack(txn.as_mut(), &rack_id, domain_uuid).await?;

            assert_eq!(changed.len(), expected_changes, "{scenario}");
        }

        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;

        let counts: (i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*) FILTER (
                    WHERE deleted IS NULL AND nvlink_domain_uuid = $1
                ),
                COUNT(*) FILTER (
                    WHERE deleted IS NOT NULL AND nvlink_domain_uuid IS NULL
                )
            FROM switches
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
    async fn stale_rack_domain_lookup_flags_live_switches_missing_the_domain(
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
            let mut switch = create_seeded_discovered(&mut txn, seed, rack).await?;
            sqlx::query("UPDATE switches SET rack_id = $1, nvlink_domain_uuid = $2 WHERE id = $3")
                .bind(RackId::new(rack))
                .bind(stored_domain)
                .bind(switch.id)
                .execute(txn.as_mut())
                .await?;
            if deleted {
                mark_as_deleted(&mut switch, txn.as_mut()).await?;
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

    #[crate::sqlx_test]
    async fn test_find_ready_control_plane_configured_switch_ids_in_rack(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rack_id: RackId = "rack-sw-find".parse().unwrap();
        let other_rack_id: RackId = "rack-other".parse().unwrap();
        let rack_profile_id = RackProfileId::new("NVL72");
        let mut txn = pool.txn_begin().await?;
        crate::rack::create(
            txn.as_mut(),
            &rack_id,
            Some(&rack_profile_id),
            &RackConfig::default(),
            None,
        )
        .await?;
        crate::rack::create(
            txn.as_mut(),
            &other_rack_id,
            Some(&rack_profile_id),
            &RackConfig::default(),
            None,
        )
        .await?;
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        let matching_switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        let wrong_fm_switch = create_seeded_discovered(&mut txn, 2, "Switch2").await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        let other_rack_switch = create_seeded_discovered(&mut txn, 4, "Switch4").await?;
        txn.commit().await?;

        let configured_status = FabricManagerStatus {
            fabric_manager_state: FabricManagerState::Ok,
            addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
            reason: None,
            error_message: None,
        };

        let mut txn = pool.txn_begin().await?;
        for (switch_id, rack, fm_status) in [
            (matching_switch.id, &rack_id, Some(&configured_status)),
            (wrong_fm_switch.id, &rack_id, None),
            (
                other_rack_switch.id,
                &other_rack_id,
                Some(&configured_status),
            ),
        ] {
            sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
                .bind(rack)
                .bind(switch_id)
                .execute(txn.as_mut())
                .await?;

            let switch = find_by_id(txn.as_mut(), &switch_id)
                .await?
                .expect("switch should exist");
            let updated = try_update_controller_state(
                txn.as_mut(),
                switch_id,
                switch.controller_state.version,
                switch.controller_state.version.increment(),
                &SwitchControllerState::Ready,
            )
            .await?;
            assert_eq!(
                updated,
                ConditionalWrite::Applied(()),
                "setup should update switch controller state with the current version"
            );

            if let Some(status) = fm_status {
                update_fabric_manager_status(txn.as_mut(), switch_id, Some(status)).await?;
            }
        }
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        let found =
            find_ready_control_plane_configured_switch_ids_in_rack(txn.as_mut(), &rack_id).await?;
        assert_eq!(found, vec![matching_switch.id]);

        let found_other =
            find_ready_control_plane_configured_switch_ids_in_rack(txn.as_mut(), &other_rack_id)
                .await?;
        assert_eq!(found_other, vec![other_rack_switch.id]);
        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_find_ready_control_plane_configured_switch_endpoints_prefers_primary(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rack_id: RackId = "rack-sw-endpoint".parse().unwrap();
        let rack_profile_id = RackProfileId::new("NVL72");
        let mut txn = pool.txn_begin().await?;
        crate::rack::create(
            txn.as_mut(),
            &rack_id,
            Some(&rack_profile_id),
            &RackConfig::default(),
            None,
        )
        .await?;
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        let secondary_switch = create_seeded_discovered(&mut txn, 1, "Switch1").await?;
        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        let primary_switch = create_seeded_discovered(&mut txn, 2, "Switch2").await?;
        txn.commit().await?;

        let configured_status = FabricManagerStatus {
            fabric_manager_state: FabricManagerState::Ok,
            addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
            reason: None,
            error_message: None,
        };

        let mut txn = pool.txn_begin().await?;
        for switch_id in [secondary_switch.id, primary_switch.id] {
            sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
                .bind(&rack_id)
                .bind(switch_id)
                .execute(txn.as_mut())
                .await?;

            let switch = find_by_id(txn.as_mut(), &switch_id)
                .await?
                .expect("switch should exist");
            let updated = try_update_controller_state(
                txn.as_mut(),
                switch_id,
                switch.controller_state.version,
                switch.controller_state.version.increment(),
                &SwitchControllerState::Ready,
            )
            .await?;
            assert_eq!(
                updated,
                ConditionalWrite::Applied(()),
                "setup should update switch controller state with the current version"
            );

            update_fabric_manager_status(txn.as_mut(), switch_id, Some(&configured_status)).await?;
        }
        set_primary_switch_for_rack(txn.as_mut(), &rack_id, &primary_switch.id).await?;

        let expected_nvos_ip = find_switch_endpoints_by_ids(txn.as_mut(), &[primary_switch.id])
            .await?
            .pop()
            .expect("primary switch endpoint")
            .nvos_ip
            .expect("primary switch nvos ip");

        let endpoints = find_ready_control_plane_configured_switch_endpoints(txn.as_mut()).await?;
        let rack_endpoints = endpoints
            .into_iter()
            .filter(|endpoint| endpoint.rack_id == rack_id)
            .collect::<Vec<_>>();

        assert_eq!(rack_endpoints.len(), 1);
        assert_eq!(rack_endpoints[0].switch_id, primary_switch.id);
        assert_eq!(rack_endpoints[0].rack_id, rack_id);
        assert!(rack_endpoints[0].is_primary);
        assert_eq!(rack_endpoints[0].nvos_ip, expected_nvos_ip);

        // The by-ids form keeps every qualifying switch, primary first, and
        // only among the requested IDs.
        let candidates = find_ready_control_plane_configured_switch_endpoints_by_ids(
            txn.as_mut(),
            &[secondary_switch.id, primary_switch.id],
        )
        .await?;
        assert_eq!(
            candidates
                .iter()
                .map(|row| (row.switch_id, row.is_primary))
                .collect::<Vec<_>>(),
            vec![(primary_switch.id, true), (secondary_switch.id, false)]
        );
        let only_secondary = find_ready_control_plane_configured_switch_endpoints_by_ids(
            txn.as_mut(),
            &[secondary_switch.id],
        )
        .await?;
        assert_eq!(
            only_secondary
                .iter()
                .map(|row| row.switch_id)
                .collect::<Vec<_>>(),
            vec![secondary_switch.id]
        );

        let primary_nvos_mac = find_switch_endpoints_by_ids(txn.as_mut(), &[primary_switch.id])
            .await?
            .pop()
            .and_then(|endpoint| endpoint.nvos_mac)
            .expect("primary switch has an NVOS MAC");
        sqlx::query(
            "DELETE FROM machine_interface_addresses WHERE interface_id IN
             (SELECT id FROM machine_interfaces WHERE mac_address = $1)",
        )
        .bind(primary_nvos_mac)
        .execute(txn.as_mut())
        .await?;

        let endpoints = find_ready_control_plane_configured_switch_endpoints(txn.as_mut()).await?;
        let rack_endpoints = endpoints
            .into_iter()
            .filter(|endpoint| endpoint.rack_id == rack_id)
            .collect::<Vec<_>>();
        assert_eq!(rack_endpoints.len(), 1);
        assert_eq!(
            rack_endpoints[0].switch_id, secondary_switch.id,
            "an unaddressed preferred switch must not hide an addressed peer"
        );
        let candidates = find_ready_control_plane_configured_switch_endpoints_by_ids(
            txn.as_mut(),
            &[secondary_switch.id, primary_switch.id],
        )
        .await?;
        assert_eq!(
            candidates
                .iter()
                .map(|row| row.switch_id)
                .collect::<Vec<_>>(),
            vec![secondary_switch.id],
            "an unaddressed switch is excluded from the by-ids candidates"
        );
        txn.rollback().await?;

        Ok(())
    }

    /// The force-converge escape hatch: a switch's BMC MAC resolves back
    /// to its id, the boolean flag round-trips through the load path, and both
    /// mutating DAOs surface a clean not-found for an unknown switch.
    #[crate::sqlx_test]
    async fn test_force_bmc_rotation_flag_and_mac_resolution(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let switch = create_seeded_discovered(&mut txn, 7, "Switch7").await?;
        txn.commit().await?;
        let bmc_mac = switch.bmc_mac_address.expect("seeded switch has a BMC MAC");

        let mut txn = pool.txn_begin().await?;

        // The switch's own BMC MAC resolves to its id; an unrelated MAC does not.
        assert_eq!(
            find_switch_id_by_bmc_mac(txn.as_mut(), bmc_mac).await?,
            Some(switch.id)
        );
        let unrelated_mac: MacAddress = "02:00:00:00:ff:ff".parse()?;
        assert_eq!(
            find_switch_id_by_bmc_mac(txn.as_mut(), unrelated_mac).await?,
            None
        );

        // The flag defaults false, set flips it, and clear resets it -- observed
        // through the standard load path.
        let is_requested = |switch: Option<Switch>| {
            switch
                .expect("switch exists")
                .bmc_credential_rotation_requested
        };
        assert!(
            !is_requested(find_by_id(txn.as_mut(), &switch.id).await?),
            "flag defaults to false"
        );
        set_bmc_credential_rotation_requested(txn.as_mut(), switch.id).await?;
        assert!(
            is_requested(find_by_id(txn.as_mut(), &switch.id).await?),
            "set records the request"
        );
        clear_bmc_credential_rotation_requested(txn.as_mut(), switch.id).await?;
        assert!(
            !is_requested(find_by_id(txn.as_mut(), &switch.id).await?),
            "clear resets the request"
        );

        // An unknown switch id yields NotFound (via `RETURNING id`), not a
        // generic wrapped error.
        let ghost =
            SwitchId::from_str("sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60")?;
        assert!(matches!(
            set_bmc_credential_rotation_requested(txn.as_mut(), ghost).await,
            Err(DatabaseError::NotFoundError { kind: "switch", .. })
        ));
        assert!(matches!(
            clear_bmc_credential_rotation_requested(txn.as_mut(), ghost).await,
            Err(DatabaseError::NotFoundError { kind: "switch", .. })
        ));

        txn.rollback().await?;
        Ok(())
    }

    /// The pre-ingestion endpoint resolver is anchored on
    /// `expected_switches.bmc_mac_address` (no `switches` row): it resolves the
    /// BMC IP from an underlay-segment BMC interface, joins the NVOS MAC/IP by
    /// `expected_switch_nvos_interfaces`, preferring the primary, and builds the NVOS hostname from the
    /// interface hostname plus its domain. A BMC interface on a non-underlay
    /// segment must not resolve.
    #[crate::sqlx_test]
    async fn test_find_switch_endpoints_by_bmc_macs_resolves_bmc_and_nvos(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let bmc_mac_a = "02:00:00:00:0c:01";
        let nvos_mac_a = "02:00:00:00:0c:02";
        let bmc_ip_a: IpAddr = "10.40.50.1".parse()?;
        let nvos_ip_a: IpAddr = "10.40.50.2".parse()?;
        // SW-B's BMC lands on a tenant (non-underlay) segment, so it must be
        // excluded even though its expected record and interface exist.
        let bmc_mac_b = "02:00:00:00:0c:11";

        sqlx::query(
            "INSERT INTO expected_switches
                 (serial_number, bmc_mac_address, bmc_username, bmc_password)
             VALUES ('SW-A', $1::macaddr, 'admin', 'pw'),
                    ('SW-B', $2::macaddr, 'admin', 'pw')",
        )
        .bind(bmc_mac_a)
        .bind(bmc_mac_b)
        .execute(txn.as_mut())
        .await?;

        // NVOS ports live in their own table; SW-A has a single primary port.
        sqlx::query(
            "INSERT INTO expected_switch_nvos_interfaces (mac_address, bmc_mac_address, is_primary)
             VALUES ($1::macaddr, $2::macaddr, true)",
        )
        .bind(nvos_mac_a)
        .bind(bmc_mac_a)
        .execute(txn.as_mut())
        .await?;

        let underlay_segment: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ('sw-underlay', 'V1-T0', 'underlay') RETURNING id",
        )
        .fetch_one(txn.as_mut())
        .await?;
        let tenant_segment: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ('sw-tenant', 'V1-T0', 'tenant') RETURNING id",
        )
        .fetch_one(txn.as_mut())
        .await?;

        let domain_id: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO domains (name) VALUES ('example.com') RETURNING id")
                .fetch_one(txn.as_mut())
                .await?;

        // SW-A: BMC on underlay, NVOS with a domain for the SNI hostname.
        let bmc_iface_a: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (segment_id, mac_address, primary_interface, hostname, interface_type)
             VALUES ($1, $2::macaddr, false, 'bmc-a', 'Bmc') RETURNING id",
        )
        .bind(underlay_segment)
        .bind(bmc_mac_a)
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            bmc_iface_a,
            bmc_ip_a,
            AllocationType::Dhcp,
        )
        .await?;

        let nvos_iface_a: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (segment_id, mac_address, primary_interface, hostname, interface_type, domain_id)
             VALUES ($1, $2::macaddr, false, 'nvos-a', 'Data', $3) RETURNING id",
        )
        .bind(underlay_segment)
        .bind(nvos_mac_a)
        .bind(domain_id)
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            nvos_iface_a,
            nvos_ip_a,
            AllocationType::Dhcp,
        )
        .await?;

        // SW-B: BMC on a tenant segment (must be excluded by the underlay filter).
        let bmc_iface_b: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (segment_id, mac_address, primary_interface, hostname, interface_type)
             VALUES ($1, $2::macaddr, false, 'bmc-b', 'Bmc') RETURNING id",
        )
        .bind(tenant_segment)
        .bind(bmc_mac_b)
        .fetch_one(txn.as_mut())
        .await?;
        crate::machine_interface_address::insert(
            txn.as_mut(),
            bmc_iface_b,
            "10.40.50.11".parse::<IpAddr>()?,
            AllocationType::Dhcp,
        )
        .await?;

        let endpoints = find_switch_endpoints_by_bmc_macs(
            txn.as_mut(),
            &[bmc_mac_a.parse()?, bmc_mac_b.parse()?],
        )
        .await?;

        assert_eq!(
            endpoints.len(),
            1,
            "only the underlay-BMC switch should resolve"
        );
        let endpoint = &endpoints[0];
        assert_eq!(endpoint.bmc_mac, bmc_mac_a.parse()?);
        assert_eq!(endpoint.bmc_ip, bmc_ip_a);
        assert_eq!(endpoint.nvos_mac, Some(nvos_mac_a.parse()?));
        assert_eq!(endpoint.nvos_ip, Some(nvos_ip_a));
        assert_eq!(
            endpoint.nvos_hostname.as_deref(),
            Some("nvos-a.example.com")
        );

        txn.rollback().await?;
        Ok(())
    }

    /// `create_switches` skips a switch only when its BMC MAC is in this set,
    /// so membership must match `find_by_bmc_mac_address`, deleted switches
    /// included, and a switch without a BMC MAC contributes nothing.
    #[crate::sqlx_test]
    async fn find_all_bmc_mac_addresses_matches_single_lookup(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let live = create_seeded_discovered(&mut txn, 31, "live switch").await?;
        let mut deleted = create_seeded_discovered(&mut txn, 32, "deleted switch").await?;
        mark_as_deleted(&mut deleted, txn.as_mut()).await?;
        create(
            txn.as_mut(),
            &NewSwitch {
                id: switch_id::from_hardware_info(
                    "SW-SN-NO-BMC-MAC",
                    "NVIDIA",
                    "Switch",
                    SwitchIdSource::ProductBoardChassisSerial,
                    SwitchType::NvLink,
                )?,
                config: SwitchConfig {
                    name: "switch without BMC MAC".to_string(),
                    enable_nmxc: false,
                    fabric_manager_config: None,
                },
                bmc_mac_address: None,
                metadata: None,
                rack_id: None,
                slot_number: None,
                tray_index: None,
            },
        )
        .await?;

        let batch = find_all_bmc_mac_addresses(txn.as_mut()).await?;

        for switch in [&live, &deleted] {
            let mac = switch
                .bmc_mac_address
                .expect("seeded switches carry a BMC MAC");
            let single = find_by_bmc_mac_address(txn.as_mut(), mac).await?;
            assert_eq!(
                batch.contains(&mac),
                single.is_some(),
                "batch and single lookup disagree for {mac}"
            );
        }
        // Guard against both sides agreeing only because both are empty.
        assert_eq!(batch.len(), 2);

        txn.rollback().await?;
        Ok(())
    }
    #[crate::sqlx_test]
    async fn observed_primary_rejects_new_rack_member_after_lock(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let rack = RackId::new("observed-membership");
        let mut setup = pool.txn_begin().await?;
        crate::rack::create(setup.as_mut(), &rack, None, &RackConfig::default(), None).await?;
        let observed = create_seeded_discovered(setup.as_mut(), 1, "Observed").await?;
        sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
            .bind(&rack)
            .bind(observed.id)
            .execute(setup.as_mut())
            .await?;
        setup.commit().await?;

        let mut observation = pool.txn_begin().await?;
        assert!(crate::rack::lock_for_update(observation.as_mut(), &rack).await?);
        let ids = lock_ids_for_rack(observation.as_mut(), &rack).await?;
        assert_eq!(ids, vec![observed.id]);
        // No rack FK or shared membership lock prevents this concurrent arrival.
        let newcomer = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut arrival = pool.txn_begin().await?;
            let newcomer = create_seeded_discovered(arrival.as_mut(), 2, "Newcomer").await?;
            sqlx::query("UPDATE switches SET rack_id = $1 WHERE id = $2")
                .bind(&rack)
                .bind(newcomer.id)
                .execute(arrival.as_mut())
                .await?;
            arrival.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(newcomer)
        })
        .await??;
        update_fabric_manager_status(
            observation.as_mut(),
            observed.id,
            Some(&FabricManagerStatus {
                fabric_manager_state: FabricManagerState::Ok,
                addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
                reason: None,
                error_message: None,
            }),
        )
        .await?;
        assert!(
            !set_primary_switch_for_observed_ids(observation.as_mut(), &rack, &ids, &observed.id)
                .await?
        );
        observation.rollback().await?;
        for id in [observed.id, newcomer.id] {
            let switch = find_by_id(&pool, &id).await?.unwrap();
            assert!(!switch.is_primary);
            assert!(switch.fabric_manager_status.is_none());
        }
        Ok(())
    }
}
