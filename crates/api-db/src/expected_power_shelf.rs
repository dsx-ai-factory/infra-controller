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

use carbide_uuid::rack::{RackId, RackProfileId};
use itertools::Itertools;
use mac_address::MacAddress;
use model::expected_power_shelf::{
    ExpectedPowerShelf, ExpectedPowerShelfRequest, LinkedExpectedPowerShelf,
};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult, Transaction};

const SQL_VIOLATION_DUPLICATE_MAC: &str = "expected_power_shelves_bmc_mac_address_key";

pub async fn find_by_bmc_mac_address(
    conn: impl DbReader<'_>,
    bmc_mac_address: MacAddress,
) -> DatabaseResult<Option<ExpectedPowerShelf>> {
    let sql = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves WHERE bmc_mac_address=$1";
    sqlx::query_as(sql)
        .bind(bmc_mac_address)
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

pub async fn find_by_id(
    conn: impl DbReader<'_>,
    id: Uuid,
) -> Result<Option<ExpectedPowerShelf>, DatabaseError> {
    let sql = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves WHERE expected_power_shelf_id=$1";
    sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Locks the selected shelf row for a later update in the same transaction.
/// Returns `None` if the shelf is missing. Committing a savepoint does not release the lock.
///
/// A connection alone does not guarantee an open transaction:
///
/// ```compile_fail
/// async fn lock_shelf(connection: &mut sqlx::PgConnection, id: uuid::Uuid) {
///     db::expected_power_shelf::find_by_id_for_update(connection, id).await.unwrap();
/// }
/// ```
pub async fn find_by_id_for_update(
    txn: &mut Transaction<'_>,
    expected_power_shelf_id: Uuid,
) -> DatabaseResult<Option<ExpectedPowerShelf>> {
    let query = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves WHERE expected_power_shelf_id=$1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(expected_power_shelf_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

pub async fn find_many_by_bmc_mac_address(
    conn: impl DbReader<'_>,
    bmc_mac_addresses: &[MacAddress],
) -> DatabaseResult<HashMap<MacAddress, ExpectedPowerShelf>> {
    let sql = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves WHERE bmc_mac_address=ANY($1)";
    let v: Vec<ExpectedPowerShelf> = sqlx::query_as(sql)
        .bind(bmc_mac_addresses)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))?;

    // expected_power_shelves has a unique constraint on bmc_mac_address,
    // but if the constraint gets dropped and we have multiple mac addresses,
    // we want this code to generate an Err and not silently drop values
    // and/or return nothing.
    v.into_iter()
        .into_group_map_by(|exp| exp.bmc_mac_address)
        .drain()
        .map(|(k, mut v)| {
            if v.len() > 1 {
                Err(DatabaseError::AlreadyFoundError {
                    kind: "ExpectedPowerShelf",
                    id: k.to_string(),
                })
            } else {
                Ok((k, v.pop().unwrap()))
            }
        })
        .collect()
}

pub async fn find_all(conn: impl DbReader<'_>) -> DatabaseResult<Vec<ExpectedPowerShelf>> {
    let sql = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves";
    sqlx::query_as(sql)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// find_all_by_rack_id returns all expected power shelves for a given rack_id.
pub async fn find_all_by_rack_id(
    conn: impl DbReader<'_>,
    rack_id: &RackId,
) -> DatabaseResult<Vec<ExpectedPowerShelf>> {
    let sql = "SELECT expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
        serial_number, bmc_ip_address, metadata_name, metadata_description,
        metadata_labels, rack_id, bmc_retain_credentials
        FROM expected_power_shelves WHERE rack_id=$1";
    sqlx::query_as(sql)
        .bind(rack_id)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// Lists every expected power shelf with its ingested shelf, if any.
///
/// An expected shelf links to a power shelf by `bmc_mac_address`. An ingested
/// shelf always has `power_shelves.bmc_mac_address` recorded, so the stored MAC
/// is never NULL.
pub async fn find_all_linked(
    conn: impl DbReader<'_>,
) -> DatabaseResult<Vec<LinkedExpectedPowerShelf>> {
    let sql = r#"
 SELECT
 eps.serial_number,
 eps.bmc_mac_address,
 ps.id AS power_shelf_id,
 eps.expected_power_shelf_id,
 ee.address AS address,
 eps.rack_id
FROM expected_power_shelves eps
 LEFT JOIN power_shelves ps ON eps.bmc_mac_address = ps.bmc_mac_address
 LEFT JOIN machine_interfaces mi ON eps.bmc_mac_address = mi.mac_address
 LEFT JOIN machine_interface_addresses mia ON mi.id = mia.interface_id
 LEFT JOIN explored_endpoints ee ON mia.address = ee.address
 ORDER BY eps.bmc_mac_address
 "#;
    sqlx::query_as(sql)
        .fetch_all(conn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))
}

/// create inserts a new expected power shelf record. If the id field is None,
/// a new UUID is generated.
pub async fn create(
    txn: &mut PgConnection,
    power_shelf: ExpectedPowerShelf,
) -> DatabaseResult<ExpectedPowerShelf> {
    let id = power_shelf
        .expected_power_shelf_id
        .unwrap_or_else(Uuid::new_v4);
    let query = "INSERT INTO expected_power_shelves
            (expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password, serial_number, bmc_ip_address, metadata_name, metadata_description, metadata_labels, rack_id, bmc_retain_credentials)
            VALUES
            ($1::uuid, $2::macaddr, $3::varchar, $4::varchar, $5::varchar, $6::inet, $7, $8, $9::jsonb, $10, $11)
            RETURNING expected_power_shelf_id, bmc_mac_address, bmc_username, bmc_password,
                serial_number, bmc_ip_address, metadata_name, metadata_description,
                metadata_labels, rack_id, bmc_retain_credentials";

    sqlx::query_as(query)
        .bind(id)
        .bind(power_shelf.bmc_mac_address)
        .bind(&power_shelf.bmc_username)
        .bind(&power_shelf.bmc_password)
        .bind(&power_shelf.serial_number)
        .bind(power_shelf.bmc_ip_address)
        .bind(&power_shelf.metadata.name)
        .bind(&power_shelf.metadata.description)
        .bind(sqlx::types::Json(&power_shelf.metadata.labels))
        .bind(&power_shelf.rack_id)
        .bind(power_shelf.bmc_retain_credentials.unwrap_or(false))
        .fetch_one(txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::Database(e) if e.constraint() == Some(SQL_VIOLATION_DUPLICATE_MAC) => {
                DatabaseError::ExpectedHostDuplicateMacAddress(power_shelf.bmc_mac_address)
            }
            _ => DatabaseError::query(query, err),
        })
}

/// find returns an expected power shelf by expected_power_shelf_id if
/// provided, otherwise by bmc_mac_address.
pub async fn find(
    conn: impl DbReader<'_>,
    req: &ExpectedPowerShelfRequest,
) -> DatabaseResult<Option<ExpectedPowerShelf>> {
    if let Some(id) = req.expected_power_shelf_id {
        find_by_id(conn, id).await
    } else if let Some(mac) = req.bmc_mac_address {
        find_by_bmc_mac_address(conn, mac).await
    } else {
        Err(DatabaseError::InvalidArgument(
            "either expected_power_shelf_id or bmc_mac_address must be provided".into(),
        ))
    }
}

/// delete deletes an expected power shelf by expected_power_shelf_id if
/// provided, otherwise by bmc_mac_address.
pub async fn delete(txn: &mut PgConnection, req: &ExpectedPowerShelfRequest) -> DatabaseResult<()> {
    if let Some(id) = req.expected_power_shelf_id {
        delete_by_id(txn, id).await
    } else if let Some(mac) = req.bmc_mac_address {
        delete_by_mac(txn, mac).await
    } else {
        Err(DatabaseError::InvalidArgument(
            "either expected_power_shelf_id or bmc_mac_address must be provided".into(),
        ))
    }
}

/// delete_by_mac deletes an expected power shelf by bmc_mac_address.
pub async fn delete_by_mac(
    txn: &mut PgConnection,
    bmc_mac_address: MacAddress,
) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_power_shelves WHERE bmc_mac_address=$1";
    let result = sqlx::query(query)
        .bind(bmc_mac_address)
        .execute(txn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;

    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_power_shelf",
            id: bmc_mac_address.to_string(),
        });
    }
    Ok(())
}

/// delete_by_id deletes an expected power shelf by expected_power_shelf_id.
pub async fn delete_by_id(txn: &mut PgConnection, id: Uuid) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_power_shelves WHERE expected_power_shelf_id=$1";
    let result = sqlx::query(query)
        .bind(id)
        .execute(txn)
        .await
        .map_err(|err| DatabaseError::query(query, err))?;

    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_power_shelf",
            id: id.to_string(),
        });
    }
    Ok(())
}

pub async fn clear(txn: &mut PgConnection) -> DatabaseResult<()> {
    let query = "DELETE FROM expected_power_shelves";

    sqlx::query(query)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|err| DatabaseError::query(query, err))
}

/// update updates an existing expected power shelf. If expected_power_shelf_id
/// is set, matches by ID; otherwise matches by bmc_mac_address.
pub async fn update(
    txn: &mut PgConnection,
    power_shelf: &ExpectedPowerShelf,
) -> DatabaseResult<()> {
    macro_rules! update_expected_power_shelf_query {
        ($column:literal, $key:expr) => {{
            let sql = concat!(
                "UPDATE expected_power_shelves \
                 SET bmc_username=$2, bmc_password=$3, serial_number=$4, bmc_ip_address=$5, \
                     metadata_name=$6, metadata_description=$7, metadata_labels=$8, rack_id=$9, \
                     bmc_retain_credentials=COALESCE($10, bmc_retain_credentials) \
                 WHERE ",
                $column,
                "=$1",
            );
            (sql, sqlx::query(sql).bind($key))
        }};
    }

    let (sql, query) = match power_shelf.expected_power_shelf_id {
        Some(id) => update_expected_power_shelf_query!("expected_power_shelf_id", id),
        None => update_expected_power_shelf_query!("bmc_mac_address", power_shelf.bmc_mac_address),
    };

    let result = query
        .bind(&power_shelf.bmc_username)
        .bind(&power_shelf.bmc_password)
        .bind(&power_shelf.serial_number)
        .bind(power_shelf.bmc_ip_address)
        .bind(&power_shelf.metadata.name)
        .bind(&power_shelf.metadata.description)
        .bind(sqlx::types::Json(&power_shelf.metadata.labels))
        .bind(&power_shelf.rack_id)
        .bind(power_shelf.bmc_retain_credentials)
        .execute(&mut *txn)
        .await
        .map_err(|err| DatabaseError::query(sql, err))?;

    if result.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "expected_power_shelf",
            id: match power_shelf.expected_power_shelf_id {
                Some(id) => id.to_string(),
                None => power_shelf.bmc_mac_address.to_string(),
            },
        });
    }
    Ok(())
}

/// fn will insert rows that are not currently present in DB for each expected_power_shelf arg in list,
/// but will NOT overwrite existing rows matching by MAC addr.
pub async fn create_missing_from(
    txn: &mut PgConnection,
    expected_power_shelves: &[ExpectedPowerShelf],
) -> DatabaseResult<()> {
    let existing_power_shelves = find_all(&mut *txn).await?;
    let existing_macs: HashSet<MacAddress> = existing_power_shelves
        .into_iter()
        .map(|power_shelf| power_shelf.bmc_mac_address)
        .collect();

    for expected_power_shelf in expected_power_shelves {
        if existing_macs.contains(&expected_power_shelf.bmc_mac_address) {
            tracing::debug!(
                bmc_mac_address = %expected_power_shelf.bmc_mac_address,
                "Expected power shelf already exists; not overwriting",
            );
            continue;
        }

        create(txn, expected_power_shelf.clone()).await?;
    }

    Ok(())
}

/// RMS rack identity for a power shelf that does not yet have a `power_shelves`
/// row, resolved from the expected inventory. Every power shelf is rack-scale
/// (RMS-managed), so this serves the pre-ingestion power and firmware paths for
/// any shelf.
#[derive(Debug, sqlx::FromRow)]
pub struct PreIngestionPowerShelfRmsIdentity {
    pub bmc_mac_address: MacAddress,
    pub rack_id: RackId,
    pub rack_profile_id: Option<RackProfileId>,
}

/// Resolve RMS rack identities for pre-ingestion power shelves by PMC MAC.
///
/// Every power shelf is rack-scale (RMS-managed), so its expected record is
/// expected to declare a `rack_id`; that rack is required to build the RMS node
/// descriptor. The rack profile is taken from the live `racks` row when it
/// exists and otherwise from the `expected_racks` declaration, so the descriptor
/// resolves before the rack row is created. Rows missing a `rack_id` are a
/// misconfiguration and are omitted (they cannot resolve an RMS identity).
/// Mirrors `expected_switch::find_rms_identities_by_bmc_macs`.
pub async fn find_rms_identities_by_bmc_macs(
    db: impl crate::db_read::DbReader<'_>,
    bmc_macs: &[MacAddress],
) -> DatabaseResult<Vec<PreIngestionPowerShelfRmsIdentity>> {
    let sql = r#"
        SELECT
            eps.bmc_mac_address AS bmc_mac_address,
            eps.rack_id AS rack_id,
            COALESCE(r.rack_profile_id, er.rack_profile_id) AS rack_profile_id
        FROM expected_power_shelves eps
        LEFT JOIN racks r ON r.id = eps.rack_id
        LEFT JOIN expected_racks er ON er.rack_id = eps.rack_id
        WHERE eps.bmc_mac_address = ANY($1)
          AND eps.rack_id IS NOT NULL
    "#;

    sqlx::query_as(sql)
        .bind(bmc_macs)
        .fetch_all(db)
        .await
        .map_err(|err| {
            DatabaseError::new("expected_power_shelf::find_rms_identities_by_bmc_macs", err)
        })
}

#[cfg(test)]
mod tests;
