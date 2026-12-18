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

use carbide_uuid::machine::MachineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use itertools::Itertools;
use mac_address::MacAddress;
use model::expected_machine::{
    ExpectedMachine, ExpectedMachineRequest, LinkedExpectedMachine, UnexpectedMachine,
};
use model::site_explorer::EndpointExplorationReport;
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

#[cfg(test)]
mod tests;

const SQL_VIOLATION_DUPLICATE_MAC: &str = "expected_machines_bmc_mac_address_key";

/// Select every `expected_machines` column plus a JSON array of the row's DPU
/// loopback reservations, hydrated from the child table in one round trip. The
/// `$expected_machines_filter` fragment supplies the trailing `WHERE` /
/// `ORDER BY` clause. Reads hydrate loopbacks into the interface list.
///
/// This is a macro rather than a helper function on purpose: the reservations
/// live in the `expected_dpu_loopback_reservations` child table (one machine,
/// many rows), but `ExpectedMachine`'s `FromRow` decodes a single row, so a
/// correlated `json_agg` subquery collapses the child rows into one JSON column
/// named `dpu_loopback_reservations` that `FromRow` reads directly. `host(..)`
/// yields the bare address text so it parses into `Ipv4Addr` / `Ipv6Addr`. The
/// `$expected_machines_filter:literal` bound keeps the trailing `WHERE` /
/// `ORDER BY` clause a string literal, never caller input, so `concat!` can
/// assemble the entire statement at compile time.
macro_rules! select_expected_machine {
    ($expected_machines_filter:literal) => {
        concat!(
            "SELECT id, bmc_mac_address, bmc_username, bmc_password, serial_number, ",
            "fallback_dpu_serial_numbers, metadata_name, metadata_description, metadata_labels, ",
            "sku_id, host_nics, rack_id, default_pause_ingestion_and_poweron, dpf_enabled, ",
            "bmc_ip_address, bmc_retain_credentials, dpu_mode, bmc_ip_allocation, ",
            "host_lifecycle_profile, server_name, ",
            "(SELECT COALESCE(json_agg(json_build_object(",
            "'dpu_oob_net0_mac_address', r.dpu_oob_net0_mac_address, ",
            "'loopback_ipv4', host(r.loopback_ipv4), ",
            "'loopback_ipv6', host(r.loopback_ipv6)) ORDER BY r.dpu_oob_net0_mac_address), '[]'::json) ",
            "FROM expected_dpu_loopback_reservations r ",
            "WHERE r.host_bmc_mac_address = expected_machines.bmc_mac_address) AS dpu_loopback_reservations ",
            "FROM expected_machines ",
            $expected_machines_filter,
        )
    };
}

pub async fn find_by_bmc_mac_address(
    txn: impl DbReader<'_>,
    bmc_mac_address: MacAddress,
) -> Result<Option<ExpectedMachine>, DatabaseError> {
    let sql = select_expected_machine!("WHERE bmc_mac_address=$1");
    sqlx::query_as(sql)
        .bind(bmc_mac_address)
        .fetch_optional(txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Reject Fixed supersession of a parked address when DHCP selects another
/// machine's declaration. A top-level BMC takes precedence, followed by the
/// lowest-ID nested declaration, just as in [`find_for_dhcp`].
///
/// This checks existing ownership, not concurrent registration of a new owner.
/// Callers must repeat the check under the parked row's lock before release:
/// interface deletion can park an active address after an earlier check.
///
/// # Arguments
///
/// * `db` - Connection supplying the inventory snapshot.
/// * `owner_bmc_mac` - BMC MAC of the machine declaring the Fixed address.
/// * `mac` - Interface MAC whose previous reservation would be released.
/// * `address` - An address selecting the reservation's address family.
pub async fn validate_fixed_address_owner(
    db: impl DbReader<'_>,
    owner_bmc_mac: MacAddress,
    mac: MacAddress,
    address: IpAddr,
) -> DatabaseResult<()> {
    if mac == owner_bmc_mac {
        return Ok(());
    }
    let query = "SELECT e.id, a.address FROM (
            SELECT id, bmc_mac_address FROM expected_machines
            WHERE bmc_mac_address = $1 OR host_nics @> $3::jsonb
            ORDER BY (bmc_mac_address = $1) DESC, id LIMIT 1
        ) e
        JOIN machine_interface_addresses a ON a.reserved_by_mac = $1
        WHERE e.bmc_mac_address <> $4 AND a.interface_id IS NULL
            AND family(a.address) = family($2::inet)";
    let owner: Option<(Uuid, IpAddr)> = sqlx::query_as(query)
        .bind(mac)
        .bind(address)
        .bind(sqlx::types::Json(
            serde_json::json!([{ "mac_address": mac.to_string() }]),
        ))
        .bind(owner_bmc_mac)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if let Some((owner, reserved)) = owner {
        return Err(DatabaseError::FailedPrecondition(format!(
            "reserved address {reserved} for MAC {mac} belongs to ExpectedMachine {owner}'s DHCP declaration; change that declaration instead",
        )));
    }
    Ok(())
}

pub async fn find_by_id(
    txn: impl DbReader<'_>,
    id: Uuid,
) -> Result<Option<ExpectedMachine>, DatabaseError> {
    let sql = select_expected_machine!("WHERE id=$1");
    sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

pub async fn find_many_by_bmc_mac_address(
    conn: impl DbReader<'_>,
    bmc_mac_addresses: &[MacAddress],
) -> DatabaseResult<HashMap<MacAddress, ExpectedMachine>> {
    let sql = select_expected_machine!("WHERE bmc_mac_address=ANY($1)");
    let v: Vec<ExpectedMachine> = sqlx::query_as(sql)
        .bind(bmc_mac_addresses)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))?;

    // expected_machines has a unique constraint on bmc_mac_address,
    // but if the constraint gets dropped and we have multiple mac addresses,
    // we want this code to generate an Err and not silently drop values
    // and/or return nothing.
    v.into_iter()
        .into_group_map_by(|exp| exp.bmc_mac_address)
        .drain()
        .map(|(k, mut v)| {
            if v.len() > 1 {
                Err(DatabaseError::AlreadyFoundError {
                    kind: "ExpectedMachine",
                    id: k.to_string(),
                })
            } else {
                Ok((k, v.pop().unwrap()))
            }
        })
        .collect()
}

/// RMS rack identity for a compute tray that does not yet have a machine row,
/// resolved from the expected inventory. Used for pre-ingestion firmware
/// updates against rack-scale (RMS-managed) compute trays.
#[derive(Debug, sqlx::FromRow)]
pub struct PreIngestionComputeRmsIdentity {
    pub bmc_mac_address: MacAddress,
    pub rack_id: RackId,
    pub rack_profile_id: Option<RackProfileId>,
}

/// Resolve RMS rack identities for pre-ingestion compute trays by BMC MAC.
///
/// A compute tray is rack-scale (RMS-managed) exactly when its expected record
/// declares a `rack_id`; this mirrors the signal site-explorer uses to build an
/// RMS node identity at machine creation. The rack profile is taken from the
/// live `racks` row when it exists and otherwise from the `expected_racks`
/// declaration, so the descriptor resolves before the rack row is created.
/// Rows without a `rack_id` are omitted (standalone servers are not RMS-managed).
pub async fn find_rms_identities_by_bmc_macs(
    db: impl DbReader<'_>,
    bmc_mac_addresses: &[MacAddress],
) -> DatabaseResult<Vec<PreIngestionComputeRmsIdentity>> {
    let sql = r#"
        SELECT
            em.bmc_mac_address AS bmc_mac_address,
            em.rack_id AS rack_id,
            COALESCE(r.rack_profile_id, er.rack_profile_id) AS rack_profile_id
        FROM expected_machines em
        LEFT JOIN racks r ON r.id = em.rack_id
        LEFT JOIN expected_racks er ON er.rack_id = em.rack_id
        WHERE em.bmc_mac_address = ANY($1)
          AND em.rack_id IS NOT NULL
    "#;

    sqlx::query_as(sql)
        .bind(bmc_mac_addresses)
        .fetch_all(db)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Find the ExpectedMachine that declares an interface MAC.
///
/// DHCP uses this lookup when NICo is not authoritative for every address on
/// the surrounding network. The SQL keeps the physical `host_nics` column so
/// existing databases need no migration for the model rename.
pub async fn find_by_interface_mac_address(
    conn: impl DbReader<'_>,
    interface_mac_address: MacAddress,
) -> DatabaseResult<Option<ExpectedMachine>> {
    let query = select_expected_machine!("WHERE host_nics @> $1::jsonb");
    let mac_address = serde_json::json!([{ "mac_address": interface_mac_address.to_string() }]);
    sqlx::query_as(query)
        .bind(sqlx::types::Json(mac_address))
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(query, err))
}

/// Read every inventory row declaring `mac_address` as a BMC or nested interface
/// through `conn`. Nested MACs are not unique across expected machines, so a
/// topology policy check must not select only one matching row.
pub(crate) async fn find_all_by_mac_address(
    conn: impl DbReader<'_>,
    mac_address: MacAddress,
) -> DatabaseResult<Vec<ExpectedMachine>> {
    let query = select_expected_machine!("WHERE bmc_mac_address = $1 OR host_nics @> $2::jsonb");
    sqlx::query_as(query)
        .bind(mac_address)
        .bind(sqlx::types::Json(
            serde_json::json!([{ "mac_address": mac_address.to_string() }]),
        ))
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(query, err))
}

/// Lock the current inventory owner of a DHCP request's `mac_address` in `txn`.
/// BMC ownership takes precedence over a nested physical declaration. Unknown
/// MACs do not take the writer lock; known MACs are resolved again after it,
/// because ReplaceAll can change both the inventory UUID and owning BMC MAC.
/// Call before allocator or interface locks. If an owner disappears while its
/// row lock is pending, return a retry error instead of assuming Dynamic policy.
pub async fn find_for_dhcp(
    txn: &mut PgConnection,
    mac_address: MacAddress,
) -> DatabaseResult<Option<ExpectedMachine>> {
    // Check both owner forms in one snapshot: ReplaceAll can move a declared
    // MAC from a nested interface to a BMC between separate reads. A BMC hit
    // avoids scanning nested declarations, and neither probe hydrates inventory.
    let nested_mac =
        sqlx::types::Json(serde_json::json!([{ "mac_address": mac_address.to_string() }]));
    let query = "SELECT CASE
        WHEN EXISTS (SELECT 1 FROM expected_machines WHERE bmc_mac_address = $1) THEN true
        ELSE EXISTS (SELECT 1 FROM expected_machines WHERE host_nics @> $2::jsonb)
        END";
    let declared: bool = sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(&nested_mac)
        .fetch_one(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if !declared {
        return Ok(None);
    }
    lock_table_for_update(txn).await?;
    // Select BMC and nested owners in one snapshot so a concurrent inventory
    // insert cannot change BMC precedence between separate candidate lookups.
    let query = "SELECT id FROM expected_machines
        WHERE bmc_mac_address = $1 OR host_nics @> $2::jsonb
        ORDER BY (bmc_mac_address = $1) DESC, id LIMIT 1 FOR UPDATE";
    let id: Option<Uuid> = sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(nested_mac)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let Some(id) = id else {
        return Err(DatabaseError::FailedPrecondition(format!(
            "inventory owner for MAC {mac_address} changed during DHCP allocation; retry the request",
        )));
    };
    find_by_id(txn, id).await
}

pub async fn find_one_linked(
    conn: impl DbReader<'_>,
    bmc_mac_address: MacAddress,
) -> DatabaseResult<Option<LinkedExpectedMachine>> {
    let sql = r#"
 SELECT
 em.serial_number,
 em.bmc_mac_address,
 mi.id AS interface_id,
 ee.address AS address,
 mi.machine_id,
 em.id AS expected_machine_id
FROM expected_machines em
 LEFT JOIN machine_interfaces mi ON em.bmc_mac_address = mi.mac_address
 LEFT JOIN machine_interface_addresses mia ON mi.id = mia.interface_id
 LEFT JOIN explored_endpoints ee ON mia.address = ee.address
 WHERE em.bmc_mac_address = $1
 ORDER BY em.bmc_mac_address
 "#;
    sqlx::query_as(sql)
        .bind(bmc_mac_address)
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

pub async fn find_all(txn: impl DbReader<'_>) -> DatabaseResult<Vec<ExpectedMachine>> {
    let sql = select_expected_machine!("");
    sqlx::query_as(sql)
        .fetch_all(txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Lock expected-machine writes and return the inventory being replaced.
///
/// Older clients omit interface fields they do not know about. Replace-all
/// reads those values before clearing the table, so the read must exclude
/// concurrent inserts, updates, and deletes until the replacement transaction
/// commits. Replace-all is rare, so a table-level writer lock keeps the complete
/// inventory operation easy to reason about.
pub async fn find_all_for_replace(txn: &mut PgConnection) -> DatabaseResult<Vec<ExpectedMachine>> {
    let lock = "LOCK TABLE expected_machines IN SHARE ROW EXCLUSIVE MODE";
    sqlx::query(lock)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(lock, error))?;

    let query = select_expected_machine!("ORDER BY id");
    sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// find_all_by_rack_id returns all expected machines for a given rack_id.
pub async fn find_all_by_rack_id(
    conn: impl DbReader<'_>,
    rack_id: &RackId,
) -> DatabaseResult<Vec<ExpectedMachine>> {
    let sql = select_expected_machine!("WHERE rack_id=$1");
    sqlx::query_as(sql)
        .bind(rack_id)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

pub async fn find_all_linked(txn: impl DbReader<'_>) -> DatabaseResult<Vec<LinkedExpectedMachine>> {
    let sql = r#"
 SELECT
 em.serial_number,
 em.bmc_mac_address,
 mi.id AS interface_id,
 ee.address AS address,
 mi.machine_id,
 em.id AS expected_machine_id
FROM expected_machines em
 LEFT JOIN machine_interfaces mi ON em.bmc_mac_address = mi.mac_address
 LEFT JOIN machine_interface_addresses mia ON mi.id = mia.interface_id
 LEFT JOIN explored_endpoints ee ON mia.address = ee.address
 ORDER BY em.bmc_mac_address
 "#;
    sqlx::query_as(sql)
        .fetch_all(txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Returns host BMC endpoints that Site Explorer has explored but whose MAC is
/// not listed in any of `expected_machines`, `expected_power_shelves`, or
/// `expected_switches`. DPUs, power shelves, and switches are filtered out so
/// the result only contains actual host BMCs. Rows with `machine_id = Some`
/// are orphans (already ingested before the `expected_machines` entry was
/// removed).
pub async fn find_all_unexpected(txn: impl DbReader<'_>) -> DatabaseResult<Vec<UnexpectedMachine>> {
    #[derive(FromRow)]
    struct UnexpectedRow {
        address: IpAddr,
        bmc_mac_address: MacAddress,
        exploration_report: sqlx::types::Json<EndpointExplorationReport>,
        machine_id: Option<MachineId>,
    }

    let sql = r#"
SELECT
    ee.address,
    mi.mac_address AS bmc_mac_address,
    ee.exploration_report,
    mi.machine_id
FROM explored_endpoints ee
    LEFT JOIN machine_interface_addresses mia ON ee.address = mia.address
    LEFT JOIN machine_interfaces mi ON mia.interface_id = mi.id
WHERE mi.mac_address IS NOT NULL
  AND ee.exploration_report->>'EndpointType' = 'Bmc'
  AND mi.mac_address NOT IN (SELECT bmc_mac_address FROM expected_machines)
  AND mi.mac_address NOT IN (SELECT bmc_mac_address FROM expected_power_shelves)
  AND mi.mac_address NOT IN (SELECT bmc_mac_address FROM expected_switches)
ORDER BY ee.address
    "#;

    let rows: Vec<UnexpectedRow> = sqlx::query_as(sql)
        .fetch_all(txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))?;

    Ok(rows
        .into_iter()
        .filter(|row| {
            !row.exploration_report.0.is_dpu()
                && !row.exploration_report.0.is_power_shelf()
                && !row.exploration_report.0.is_switch()
        })
        .map(|row| UnexpectedMachine {
            address: row.address,
            bmc_mac_address: row.bmc_mac_address,
            machine_id: row.machine_id,
        })
        .collect())
}

pub async fn update_bmc_credentials<'a>(
    value: &'a mut ExpectedMachine,
    txn: &mut PgConnection,
    bmc_username: String,
    bmc_password: String,
) -> DatabaseResult<&'a mut ExpectedMachine> {
    let query = "UPDATE expected_machines SET bmc_username=$1, bmc_password=$2 WHERE bmc_mac_address=$3 RETURNING bmc_mac_address";

    sqlx::query_as::<_, ()>(query)
        .bind(&bmc_username)
        .bind(&bmc_password)
        .bind(value.bmc_mac_address)
        .fetch_one(txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                kind: "expected_machine",
                id: value.bmc_mac_address.to_string(),
            },
            _ => DatabaseError::query(query, err),
        })?;

    value.data.bmc_username = bmc_username;
    value.data.bmc_password = bmc_password;

    Ok(value)
}

/// Inserts a new expected machine row. If the id field is None, a new UUID is generated.
///
/// Persisted `bmc_ip_address` is the configured static BMC IP; the API layer is responsible for
/// creating/updating the matching `machine_interface` rows before calling this (see
/// `preallocate_machine_interface` / `update_preallocated_machine_interface`).
pub async fn create(
    txn: &mut PgConnection,
    machine: ExpectedMachine,
) -> DatabaseResult<ExpectedMachine> {
    for interface in &machine.data.interfaces {
        interface
            .validate_identity()
            .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
        interface
            .validate_ifnames()
            .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
    }
    let id = machine.id.unwrap_or_else(Uuid::new_v4);
    let query = "INSERT INTO expected_machines
            (id, bmc_mac_address, bmc_username, bmc_password, serial_number, fallback_dpu_serial_numbers, metadata_name, metadata_description, metadata_labels, sku_id, host_nics, rack_id, default_pause_ingestion_and_poweron, dpf_enabled, bmc_ip_address, bmc_retain_credentials, dpu_mode, bmc_ip_allocation, host_lifecycle_profile, server_name)
            VALUES
            ($1::uuid, $2::macaddr, $3::varchar, $4::varchar, $5::varchar, $6::text[], $7, $8, $9::jsonb, $10::varchar, $11::jsonb, $12, $13, $14, $15::inet, $16, $17, $18, $19::jsonb, $20::varchar)
            RETURNING id, bmc_mac_address, bmc_username, bmc_password, serial_number,
                fallback_dpu_serial_numbers, metadata_name, metadata_description, metadata_labels,
                sku_id, host_nics, rack_id, default_pause_ingestion_and_poweron, dpf_enabled,
                bmc_ip_address, bmc_retain_credentials, dpu_mode, bmc_ip_allocation,
                host_lifecycle_profile, server_name";

    let mut result: ExpectedMachine = sqlx::query_as(query)
        .bind(id)
        .bind(machine.bmc_mac_address)
        .bind(&machine.data.bmc_username)
        .bind(&machine.data.bmc_password)
        .bind(&machine.data.serial_number)
        .bind(&machine.data.fallback_dpu_serial_numbers)
        .bind(&machine.data.metadata.name)
        .bind(&machine.data.metadata.description)
        .bind(sqlx::types::Json(&machine.data.metadata.labels))
        .bind(&machine.data.sku_id)
        .bind(sqlx::types::Json(
            machine
                .data
                .interfaces
                .iter()
                .filter(|interface| !interface.role.is_dpu_loopback())
                .collect::<Vec<_>>(),
        ))
        .bind(&machine.data.rack_id)
        .bind(
            machine
                .data
                .default_pause_ingestion_and_poweron
                .unwrap_or(false),
        )
        .bind(machine.data.dpf_enabled.unwrap_or(true))
        .bind(machine.data.bmc_ip_address)
        .bind(machine.data.bmc_retain_credentials.unwrap_or(false))
        .bind(machine.data.dpu_policy)
        .bind(machine.data.bmc_ip_allocation)
        .bind(sqlx::types::Json(&machine.data.host_lifecycle_profile))
        .bind(&machine.data.server_name)
        .fetch_one(&mut *txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::Database(e) if e.constraint() == Some(SQL_VIOLATION_DUPLICATE_MAC) => {
                DatabaseError::ExpectedHostDuplicateMacAddress(machine.bmc_mac_address)
            }
            _ => DatabaseError::query(query, err),
        })?;

    // A new row has no reservations to preserve, so an omitted list resolves to
    // none. `RETURNING *` does not select the reservation subquery column, so
    // set the field explicitly to reflect what was persisted.
    let reservations = machine
        .data
        .dpu_loopback_reservations()
        .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
    crate::expected_dpu_loopback_reservation::replace_for_machine(
        &mut *txn,
        machine.bmc_mac_address,
        &reservations,
    )
    .await?;
    result.data.interfaces.extend(
        reservations
            .iter()
            .flat_map(model::expected_machine::DpuLoopbackReservation::interfaces),
    );
    Ok(result)
}

/// find returns an expected machine by id if provided, otherwise by bmc_mac_address.
pub async fn find(
    txn: impl DbReader<'_>,
    req: &ExpectedMachineRequest,
) -> DatabaseResult<Option<ExpectedMachine>> {
    if let Some(id) = req.id {
        find_by_id(txn, id).await
    } else if let Some(mac) = req.bmc_mac_address {
        find_by_bmc_mac_address(txn, mac).await
    } else {
        Err(DatabaseError::InvalidArgument(
            "either id or bmc_mac_address must be provided".into(),
        ))
    }
}

enum ExpectedMachineSelector {
    Id(Uuid),
    BmcMacAddress(MacAddress),
}

/// Resolve a mutation's selector before it takes the table lock needed by writers.
fn required_selector(req: &ExpectedMachineRequest) -> DatabaseResult<ExpectedMachineSelector> {
    if let Some(id) = req.id {
        Ok(ExpectedMachineSelector::Id(id))
    } else if let Some(mac_address) = req.bmc_mac_address {
        Ok(ExpectedMachineSelector::BmcMacAddress(mac_address))
    } else {
        Err(DatabaseError::InvalidArgument(
            "either id or bmc_mac_address must be provided".into(),
        ))
    }
}

/// Lock `ids` in a stable order before an atomic inventory batch starts its
/// physical address work in `txn`. A per-item lock can otherwise wait for a
/// later machine while holding the allocator lock that its DHCP request needs.
/// Reject missing IDs here: a concurrent Add could otherwise create an unlocked
/// target before the batch reaches that item. Repeated IDs share one row lock.
pub async fn lock_batch_for_update(txn: &mut PgConnection, ids: &[Uuid]) -> DatabaseResult<()> {
    lock_table_for_update(txn).await?;
    let query = "SELECT id FROM expected_machines WHERE id = ANY($1) ORDER BY id FOR UPDATE";
    let locked: Vec<Uuid> = sqlx::query_scalar(query)
        .bind(ids)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if let Some(missing) = ids.iter().find(|id| locked.binary_search(id).is_err()) {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_machine",
            id: missing.to_string(),
        });
    }
    Ok(())
}

/// Take the writer lock before row locks in `txn` so ReplaceAll cannot create
/// a table/row lock-upgrade cycle with inventory writers or initial DHCP.
async fn lock_table_for_update(txn: &mut PgConnection) -> DatabaseResult<()> {
    let lock = "LOCK TABLE expected_machines IN ROW EXCLUSIVE MODE";
    sqlx::query(lock)
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(lock, error))?;
    Ok(())
}

/// Returns the selected expected machine while locking it for the current
/// transaction.
///
/// Acquire the table lock an eventual update needs before taking the row lock.
/// Replace-all takes a stronger writer lock, so this order prevents each path
/// from holding one lock while waiting to upgrade to the other.
pub async fn find_for_update(
    txn: &mut PgConnection,
    req: &ExpectedMachineRequest,
) -> DatabaseResult<Option<ExpectedMachine>> {
    let selector = required_selector(req)?;

    lock_table_for_update(txn).await?;

    // Lock the parent row with a plain `FOR UPDATE`, then hydrate reservations
    // in a second query. A row-locking clause and the reservation subquery do
    // not compose in one statement, and the child rows do not need locking:
    // reservations are only written while this row lock is held.
    let mut machine: Option<ExpectedMachine> = match selector {
        ExpectedMachineSelector::Id(id) => {
            let query = "SELECT id, bmc_mac_address, bmc_username, bmc_password, serial_number,
                fallback_dpu_serial_numbers, metadata_name, metadata_description, metadata_labels,
                sku_id, host_nics, rack_id, default_pause_ingestion_and_poweron, dpf_enabled,
                bmc_ip_address, bmc_retain_credentials, dpu_mode, bmc_ip_allocation,
                host_lifecycle_profile, server_name
                FROM expected_machines WHERE id=$1 FOR UPDATE";
            sqlx::query_as(query)
                .bind(id)
                .fetch_optional(&mut *txn)
                .await
                .map_err(|err| DatabaseError::query(query, err))?
        }
        ExpectedMachineSelector::BmcMacAddress(mac_address) => {
            let query = "SELECT id, bmc_mac_address, bmc_username, bmc_password, serial_number,
                fallback_dpu_serial_numbers, metadata_name, metadata_description, metadata_labels,
                sku_id, host_nics, rack_id, default_pause_ingestion_and_poweron, dpf_enabled,
                bmc_ip_address, bmc_retain_credentials, dpu_mode, bmc_ip_allocation,
                host_lifecycle_profile, server_name
                FROM expected_machines WHERE bmc_mac_address=$1 FOR UPDATE";
            sqlx::query_as(query)
                .bind(mac_address)
                .fetch_optional(&mut *txn)
                .await
                .map_err(|err| DatabaseError::query(query, err))?
        }
    };

    if let Some(machine) = machine.as_mut() {
        let reservations = crate::expected_dpu_loopback_reservation::find_for_machine(
            &mut *txn,
            machine.bmc_mac_address,
        )
        .await?;
        machine.data.interfaces.extend(
            reservations
                .iter()
                .flat_map(model::expected_machine::DpuLoopbackReservation::interfaces),
        );
    }

    Ok(machine)
}

/// Locks the selected expected machine and returns its stored MAC for the deletion guard.
pub async fn find_mac_for_delete(
    txn: &mut PgConnection,
    req: &ExpectedMachineRequest,
) -> DatabaseResult<MacAddress> {
    let selector = required_selector(req)?;

    lock_table_for_update(txn).await?;

    match selector {
        ExpectedMachineSelector::Id(id) => {
            let query = "SELECT bmc_mac_address FROM expected_machines WHERE id=$1 FOR UPDATE";
            sqlx::query_scalar(query)
                .bind(id)
                .fetch_optional(txn)
                .await
                .map_err(|err| DatabaseError::query(query, err))?
                .ok_or_else(|| DatabaseError::NotFoundError {
                    kind: "expected_machine",
                    id: id.to_string(),
                })
        }
        ExpectedMachineSelector::BmcMacAddress(mac) => {
            let query =
                "SELECT bmc_mac_address FROM expected_machines WHERE bmc_mac_address=$1 FOR UPDATE";
            sqlx::query_scalar(query)
                .bind(mac)
                .fetch_optional(txn)
                .await
                .map_err(|err| DatabaseError::query(query, err))?
                .ok_or_else(|| DatabaseError::NotFoundError {
                    kind: "expected_machine",
                    id: mac.to_string(),
                })
        }
    }
}

/// Lists distinct blocking BMC MACs in order so removal can report them consistently.
/// Do not restrict to Bmc interfaces: ownership means the hardware is in use,
/// and a pre-ingestion interface may not have its type reconciled yet.
/// Match explored reports only at an address still assigned to an interface
/// with the MAC; reports whose interface or address was removed do not block.
pub async fn find_macs_with_actual_inventory(
    conn: impl DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<MacAddress>> {
    let query = "SELECT DISTINCT mi.mac_address
        FROM machine_interfaces mi
        WHERE mi.mac_address = ANY($1)
          AND (mi.machine_id IS NOT NULL OR EXISTS (
            SELECT 1
            FROM machine_interface_addresses mia
            JOIN explored_endpoints ee ON ee.address = mia.address
            WHERE mia.interface_id = mi.id
          ))
        ORDER BY mi.mac_address";
    sqlx::query_scalar(query)
        .bind(macs)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(query, err))
}

/// delete deletes an expected machine by id if provided, otherwise by bmc_mac_address.
pub async fn delete(txn: &mut PgConnection, req: &ExpectedMachineRequest) -> DatabaseResult<()> {
    if let Some(id) = req.id {
        delete_by_id(txn, id).await
    } else if let Some(mac) = req.bmc_mac_address {
        delete_by_mac(txn, mac).await
    } else {
        Err(DatabaseError::InvalidArgument(
            "either id or bmc_mac_address must be provided".into(),
        ))
    }
}

/// delete_by_mac deletes an expected machine by bmc_mac_address.
pub async fn delete_by_mac(
    txn: &mut PgConnection,
    bmc_mac_address: MacAddress,
) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_machines WHERE bmc_mac_address=$1";

    let result = sqlx::query(query)
        .bind(bmc_mac_address)
        .execute(txn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;

    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_machine",
            id: bmc_mac_address.to_string(),
        });
    }

    Ok(())
}

pub async fn delete_by_id(txn: &mut PgConnection, id: Uuid) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_machines WHERE id=$1";

    let result = sqlx::query(query)
        .bind(id)
        .execute(txn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;

    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_machine",
            id: id.to_string(),
        });
    }

    Ok(())
}

pub async fn clear(txn: &mut PgConnection) -> Result<(), DatabaseError> {
    let query = "DELETE FROM expected_machines";

    sqlx::query(query)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|e| DatabaseError::query(query, e))
}

/// Updates an existing expected machine. If id is set, matches by ID; otherwise matches by
/// `bmc_mac_address`. Includes `bmc_ip_address` when the operator configures a static BMC IP.
pub async fn update(txn: &mut PgConnection, machine: &ExpectedMachine) -> DatabaseResult<()> {
    for interface in &machine.data.interfaces {
        interface
            .validate_identity()
            .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
        interface
            .validate_ifnames()
            .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
    }
    macro_rules! update_expected_machine_query {
        ($column:literal, $key:expr) => {{
            let sql = concat!(
                "UPDATE expected_machines \
                 SET bmc_username=$2, bmc_password=$3, serial_number=$4, \
                     fallback_dpu_serial_numbers=$5, metadata_name=$6, metadata_description=$7, \
                     metadata_labels=$8, sku_id=$9, host_nics=$10::jsonb, rack_id=$11, \
                     default_pause_ingestion_and_poweron=COALESCE($12, default_pause_ingestion_and_poweron), \
                     dpf_enabled=COALESCE($13, dpf_enabled), \
                     bmc_ip_address=$14, \
                     bmc_retain_credentials=COALESCE($15, bmc_retain_credentials), \
                     dpu_mode=$16, \
                     bmc_ip_allocation=$17, \
                     host_lifecycle_profile=COALESCE($18, host_lifecycle_profile), \
                     server_name=$19 \
                 WHERE ",
                $column,
                "=$1 RETURNING bmc_mac_address",
            );
            (sql, sqlx::query_scalar(sql).bind($key))
        }};
    }

    let (sql, query) = match machine.id {
        Some(id) => update_expected_machine_query!("id", id),
        None => update_expected_machine_query!("bmc_mac_address", machine.bmc_mac_address),
    };

    let updated: Option<MacAddress> = query
        .bind(&machine.data.bmc_username)
        .bind(&machine.data.bmc_password)
        .bind(&machine.data.serial_number)
        .bind(&machine.data.fallback_dpu_serial_numbers)
        .bind(&machine.data.metadata.name)
        .bind(&machine.data.metadata.description)
        .bind(sqlx::types::Json(&machine.data.metadata.labels))
        .bind(&machine.data.sku_id)
        .bind(sqlx::types::Json(
            machine
                .data
                .interfaces
                .iter()
                .filter(|interface| !interface.role.is_dpu_loopback())
                .collect::<Vec<_>>(),
        ))
        .bind(&machine.data.rack_id)
        .bind(machine.data.default_pause_ingestion_and_poweron)
        .bind(machine.data.dpf_enabled)
        .bind(machine.data.bmc_ip_address)
        .bind(machine.data.bmc_retain_credentials)
        .bind(machine.data.dpu_policy)
        .bind(machine.data.bmc_ip_allocation)
        .bind(
            (!machine.data.host_lifecycle_profile.is_empty())
                .then_some(sqlx::types::Json(&machine.data.host_lifecycle_profile)),
        )
        .bind(&machine.data.server_name)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))?;

    let Some(bmc_mac_address) = updated else {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_machine",
            id: match machine.id {
                Some(id) => id.to_string(),
                None => machine.bmc_mac_address.to_string(),
            },
        });
    };

    // Only explicit loopback intent replaces child rows. Use the matched row's
    // MAC, since an ID-based update need not supply that MAC as its selector.
    if machine.data.replaces_dpu_loopbacks() {
        let reservations = machine
            .data
            .dpu_loopback_reservations()
            .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
        crate::expected_dpu_loopback_reservation::replace_for_machine(
            txn,
            bmc_mac_address,
            &reservations,
        )
        .await?;
    }

    Ok(())
}
