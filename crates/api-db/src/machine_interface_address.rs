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
use std::net::IpAddr;

use carbide_network::ip::{IdentifyAddressFamily, IpAddressFamily};
use carbide_uuid::machine::{MachineId, MachineInterfaceId};
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::switch::SwitchId;
use mac_address::MacAddress;
use model::allocation_type::{AllocationType, AssignStaticResult};
use model::machine_interface::InterfaceType;
use model::network_segment::NetworkSegmentType;
use sqlx::{FromRow, PgConnection};

use super::DatabaseError;
use crate::db_read::DbReader;

#[cfg(test)]
mod test_explicit_columns;
#[cfg(test)]
mod test_find_by_address;

/// Returned when an address is already held by another owner.
///
/// The owner is normally an active interface, so `segment_id` and
/// `interface_id` are populated. A reservation owns its address by MAC with no
/// active interface row, so both are `None` and the MAC identifies the owner
/// instead.
#[derive(thiserror::Error, Debug)]
pub struct AddressAlreadyInUseError {
    pub address: IpAddr,
    pub mac_address: MacAddress,
    pub segment_id: Option<NetworkSegmentId>,
    pub interface_id: Option<MachineInterfaceId>,
}

impl AddressAlreadyInUseError {
    /// Build a conflict against an active interface owner.
    pub fn active(
        address: IpAddr,
        mac_address: MacAddress,
        segment_id: NetworkSegmentId,
        interface_id: MachineInterfaceId,
    ) -> Self {
        Self {
            address,
            mac_address,
            segment_id: Some(segment_id),
            interface_id: Some(interface_id),
        }
    }
}

impl std::fmt::Display for AddressAlreadyInUseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "address already in use: {} by {}",
            self.address, self.mac_address,
        )?;
        if let Some(segment_id) = self.segment_id {
            write!(formatter, " in network segment {segment_id}")?;
        }
        match self.interface_id {
            Some(interface_id) => write!(formatter, " (interface: {interface_id})"),
            None => write!(formatter, " (reserved address)"),
        }
    }
}

#[derive(Debug, FromRow, Clone)]
pub struct MachineInterfaceAddress {
    pub address: IpAddr,
}

#[derive(Debug, FromRow, Clone)]
pub struct MachineInterfaceAddressWithType {
    pub address: IpAddr,
    pub allocation_type: AllocationType,
    /// A marked address belongs to this MAC even when its interface is deleted.
    pub reserved_by_mac: Option<MacAddress>,
}

pub async fn find_ipv4_for_interface(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
) -> Result<MachineInterfaceAddress, DatabaseError> {
    let query = "SELECT address FROM machine_interface_addresses WHERE interface_id = $1 AND family(address) = 4";
    sqlx::query_as(query)
        .bind(interface_id)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Looks up which machine interface owns an IP, with association, segment, role, and allocation
/// metadata.
///
/// The IP finder uses `interface_type` together with `allocation_type` and segment metadata to
/// distinguish static BMC addresses from static Data addresses.
pub async fn find_by_address(
    txn: impl DbReader<'_>,
    address: IpAddr,
) -> Result<Option<MachineInterfaceSearchResult>, DatabaseError> {
    let query = "SELECT mi.id, mi.machine_id, mi.switch_id, mi.interface_type,
                mi.mac_address, mi.segment_id,
                ns.name, ns.network_segment_type, mia.allocation_type
            FROM machine_interface_addresses mia
            INNER JOIN machine_interfaces mi ON mi.id = mia.interface_id
            INNER JOIN network_segments ns ON ns.id = mi.segment_id
            WHERE mia.address = $1::inet
        ";
    sqlx::query_as(query)
        .bind(address)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// The current owner of an address, whether an active interface or a MAC
/// reservation. Unlike [`find_by_address`], this reports a parked owner so
/// conflict handling can identify it without an active interface row.
#[derive(Debug, FromRow)]
struct AddressOwner {
    interface_id: Option<MachineInterfaceId>,
    mac_address: Option<MacAddress>,
    segment_id: Option<NetworkSegmentId>,
    allocation_type: AllocationType,
}

/// Look up which owner currently holds `address`, including a reservation that
/// has no active interface row. Used by the insert paths to turn a
/// unique-constraint conflict into an actionable owner.
async fn find_address_owner(
    txn: &mut PgConnection,
    address: IpAddr,
) -> Result<Option<AddressOwner>, DatabaseError> {
    let query = "SELECT mia.interface_id,
                COALESCE(mi.mac_address, mia.reserved_by_mac) AS mac_address,
                mi.segment_id, mia.allocation_type
            FROM machine_interface_addresses mia
            LEFT JOIN machine_interfaces mi ON mi.id = mia.interface_id
            WHERE mia.address = $1::inet";
    sqlx::query_as(query)
        .bind(address)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Return the active or parked address reserved for `reserved_by_mac` in
/// `family`, using `db`'s snapshot. A MAC may reserve at most one per family.
/// This is a read, not a lock for changing ownership.
pub async fn find_reserved_for_mac_family(
    db: impl DbReader<'_>,
    reserved_by_mac: MacAddress,
    family: IpAddressFamily,
) -> Result<Option<IpAddr>, DatabaseError> {
    let query = "SELECT address FROM machine_interface_addresses
        WHERE reserved_by_mac = $1::macaddr AND family(address) = $2";
    sqlx::query_scalar(query)
        .bind(reserved_by_mac)
        .bind(family.pg_family())
        .fetch_optional(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// `delete` removes all addresses during interface teardown. The caller must
/// delete the interface in the same transaction; use a scoped deletion helper
/// when the interface remains so its allocation removal is recorded.
pub async fn delete(
    txn: &mut PgConnection,
    interface_id: &MachineInterfaceId,
) -> Result<(), DatabaseError> {
    lock_interface_for_deletion(&mut *txn, *interface_id).await?;
    let query = "DELETE FROM machine_interface_addresses WHERE interface_id = $1";
    sqlx::query(query)
        .bind(interface_id)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|e| DatabaseError::query(query, e))
}

/// Lock the parent before touching its address rows. Unlike assignment,
/// deletion still succeeds when the interface has already disappeared.
/// Must run inside a transaction that remains open through the following address delete.
async fn lock_interface_for_deletion(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> Result<(), DatabaseError> {
    let query = "SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE";
    sqlx::query(query)
        .bind(interface_id)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Find all addresses for an interface, including allocation type and MAC ownership.
pub async fn find_for_interface(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
) -> Result<Vec<MachineInterfaceAddressWithType>, DatabaseError> {
    let query = "SELECT address, allocation_type, reserved_by_mac FROM machine_interface_addresses WHERE interface_id = $1";
    sqlx::query_as(query)
        .bind(interface_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Find the allocation type of the existing address for a given
/// interface and address family, if one exists.
pub async fn find_allocation_type_for_family(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> Result<Option<AllocationType>, DatabaseError> {
    let query = "SELECT allocation_type FROM machine_interface_addresses WHERE interface_id = $1 AND family(address) = $2";
    let result: Option<(AllocationType,)> = sqlx::query_as(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(result.map(|(t,)| t))
}

/// Delete the address for a given interface, address family, and
/// allocation type. Returns true if a row was deleted.
/// Locks the interface before deleting its address and recording the removal.
pub async fn delete_by_interface_family(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
    allocation_type: AllocationType,
) -> Result<bool, DatabaseError> {
    lock_interface_for_deletion(txn, interface_id).await?;
    let query = "DELETE FROM machine_interface_addresses WHERE interface_id = $1 AND family(address) = $2 AND allocation_type = $3 AND reserved_by_mac IS NULL";
    let removed = sqlx::query(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .bind(allocation_type)
        .execute(&mut *txn)
        .await
        .map(|r| r.rows_affected() > 0)
        .map_err(|e| DatabaseError::query(query, e))?;
    if removed && allocation_type != AllocationType::Slaac {
        crate::machine_interface::record_allocation_removal(txn, interface_id, family).await?;
    }
    Ok(removed)
}

/// Delete a specific address from a specific interface. Returns true if a
/// matching row was deleted. Scoping by `interface_id` ensures an operator
/// remove-address call only removes the caller's own address, never another
/// interface's row that happens to hold the same IP.
pub async fn delete_by_interface_and_address(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    address: IpAddr,
    allocation_type: AllocationType,
) -> Result<bool, DatabaseError> {
    lock_interface_for_deletion(&mut *txn, interface_id).await?;
    let query = "DELETE FROM machine_interface_addresses WHERE interface_id = $1 AND address = $2::inet AND allocation_type = $3 AND reserved_by_mac IS NULL";
    let removed = sqlx::query(query)
        .bind(interface_id)
        .bind(address)
        .bind(allocation_type)
        .execute(&mut *txn)
        .await
        .map(|r| r.rows_affected() > 0)
        .map_err(|e| DatabaseError::query(query, e))?;
    if removed && allocation_type != AllocationType::Slaac {
        crate::machine_interface::record_allocation_removal(
            txn,
            interface_id,
            address.address_family(),
        )
        .await?;
    }
    Ok(removed)
}

/// Reclaim expired DHCPv6 holds before a writer claims this address or prefix.
pub(crate) async fn reclaim_expired_duid_addresses(
    txn: &mut PgConnection,
    first: IpAddr,
    last: IpAddr,
) -> Result<(), DatabaseError> {
    if first.is_ipv6() {
        let query = "DELETE FROM machine_interface_addresses
            WHERE address BETWEEN $1::inet AND $2::inet AND duid_expires_at <= statement_timestamp()";
        sqlx::query(query)
            .bind(first)
            .bind(last)
            .execute(txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
    }
    Ok(())
}

/// `insert` assigns an unowned address to an interface.
///
/// `ON CONFLICT DO NOTHING` leaves the caller's transaction usable so we can
/// identify the current owner. Repeating the same assignment for the same
/// interface is idempotent; a different owner or allocation type returns
/// [`AddressAlreadyInUseError`]. An interface that already has another address
/// in the same family returns [`DatabaseError::FailedPrecondition`]. Allocation
/// callers decide whether to choose another address; this function only
/// attempts the requested address once.
pub async fn insert(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    address: IpAddr,
    allocation_type: AllocationType,
) -> Result<(), DatabaseError> {
    reclaim_expired_duid_addresses(txn, address, address).await?;
    let query = "INSERT INTO machine_interface_addresses (interface_id, address, allocation_type)
        VALUES ($1::uuid, $2::inet, $3)
        ON CONFLICT DO NOTHING
        RETURNING interface_id";

    let address_inserted = sqlx::query_scalar::<_, MachineInterfaceId>(query)
        .bind(interface_id)
        .bind(address)
        .bind(allocation_type)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
        .is_some();
    if address_inserted {
        return Ok(());
    }

    let Some(address_owner) = find_address_owner(&mut *txn, address).await? else {
        if let Some(existing_in_family) = find_for_interface(&mut *txn, interface_id)
            .await?
            .into_iter()
            .find(|candidate| {
                candidate
                    .address
                    .is_address_family(address.address_family())
            })
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "interface {interface_id} already has address {} in the same family as {address}",
                existing_in_family.address,
            )));
        }
        return Err(DatabaseError::internal(format!(
            "address {address} could not be assigned to interface {interface_id}, and no conflicting assignment was found"
        )));
    };
    if address_owner.interface_id == Some(interface_id)
        && address_owner.allocation_type == allocation_type
    {
        return Ok(());
    }
    let mac_address = address_owner.mac_address.ok_or_else(|| {
        DatabaseError::FailedPrecondition(format!(
            "address {address} is held by a DHCPv6 DUID lease"
        ))
    })?;
    Err(AddressAlreadyInUseError {
        address,
        mac_address,
        segment_id: address_owner.segment_id,
        interface_id: address_owner.interface_id,
    }
    .into())
}

/// Insert a parked address reservation owned by a MAC with no active interface
/// row.
///
/// The reservation still participates in the site-wide `UNIQUE (address)`
/// ownership check, so a conflict with an active interface or another
/// reservation returns [`AddressAlreadyInUseError`]. Re-inserting the same
/// `(MAC, address)` reservation is idempotent. A MAC that already holds a
/// reservation in the same family returns [`DatabaseError::FailedPrecondition`].
/// Like [`insert`], this keeps the caller's transaction usable so the owner can
/// be identified.
pub async fn insert_reserved(
    txn: &mut PgConnection,
    reserved_by_mac: MacAddress,
    address: IpAddr,
    allocation_type: AllocationType,
) -> Result<(), DatabaseError> {
    reclaim_expired_duid_addresses(txn, address, address).await?;
    let query =
        "INSERT INTO machine_interface_addresses (address, allocation_type, reserved_by_mac)
        VALUES ($1::inet, $2, $3::macaddr)
        ON CONFLICT DO NOTHING";
    let inserted = sqlx::query(query)
        .bind(address)
        .bind(allocation_type)
        .bind(reserved_by_mac)
        .execute(&mut *txn)
        .await
        .map(|result| result.rows_affected() > 0)
        .map_err(|e| DatabaseError::query(query, e))?;
    if inserted {
        return Ok(());
    }

    // The address is already owned, or this MAC already reserves an address in
    // the same family. Distinguish the two so callers get an actionable error.
    if let Some(owner) = find_address_owner(&mut *txn, address).await? {
        let mac_address = owner.mac_address.ok_or_else(|| {
            DatabaseError::FailedPrecondition(format!(
                "address {address} is held by a DHCPv6 DUID lease"
            ))
        })?;
        if owner.interface_id.is_none()
            && mac_address == reserved_by_mac
            && owner.allocation_type == allocation_type
        {
            return Ok(());
        }
        return Err(AddressAlreadyInUseError {
            address,
            mac_address,
            segment_id: owner.segment_id,
            interface_id: owner.interface_id,
        }
        .into());
    }

    if let Some(existing) =
        find_reserved_for_mac_family(&mut *txn, reserved_by_mac, address.address_family()).await?
    {
        return Err(DatabaseError::FailedPrecondition(format!(
            "MAC {reserved_by_mac} already has a reserved address {existing} in the same family as {address}"
        )));
    }

    Err(DatabaseError::internal(format!(
        "reserved address {address} for MAC {reserved_by_mac} could not be inserted, and no conflicting reservation was found"
    )))
}

/// Address ownership recorded for a MAC, either active or parked. The query
/// returning this value determines whether an interface is still attached.
#[derive(Debug, FromRow, Clone, PartialEq, Eq)]
pub struct ReservedAddress {
    pub address: IpAddr,
    pub reserved_by_mac: MacAddress,
    pub allocation_type: AllocationType,
}

/// Return the active reservation for one interface family. This is separate
/// from the operator's parked-only listing; callers that mutate the address
/// must first hold the interface lock used by marking and teardown.
pub async fn find_active_reserved(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> Result<Option<ReservedAddress>, DatabaseError> {
    let query = "SELECT address, reserved_by_mac, allocation_type
        FROM machine_interface_addresses
        WHERE interface_id = $1 AND family(address) = $2 AND reserved_by_mac IS NOT NULL";
    sqlx::query_as(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .fetch_optional(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Mark an interface's address in `family` for cross-lifetime preservation by
/// recording the interface's own MAC in `reserved_by_mac`.
///
/// The row stays active (its `interface_id` is unchanged); the marker records
/// the intent so a later teardown parks the address regardless of the current
/// `ExpectedMachine` declaration. Returns whether a row was marked. Idempotent:
/// re-marking an already-marked row is a no-op that still reports success.
///
/// The interface is locked first, on the same row lock [`park_reserved`] and
/// interface teardown take. Without it a mark could commit between a concurrent
/// teardown's park and its address delete: the mark would report success while
/// the delete removed the freshly marked row, silently losing the reservation.
/// Holding the lock forces the mark to either land before teardown (so the park
/// preserves it) or observe the deleted interface and report `false`.
pub async fn mark_reserved(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> Result<bool, DatabaseError> {
    lock_interface_for_deletion(&mut *txn, interface_id).await?;
    let query = "UPDATE machine_interface_addresses AS mia
        SET reserved_by_mac = mi.mac_address
        FROM machine_interfaces AS mi
        WHERE mia.interface_id = $1 AND mi.id = $1 AND family(mia.address) = $2";
    sqlx::query(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .execute(txn)
        .await
        .map(|result| result.rows_affected() > 0)
        .map_err(|e| DatabaseError::query(query, e))
}

/// Park every marked address of an interface before its row is deleted,
/// converting each to a reservation owned by its MAC with no active interface.
///
/// Unmarked addresses are left in place for the caller's own row deletion. The
/// interface is locked first so the park and the following delete see a stable
/// row set. Returns the parked addresses.
pub async fn park_reserved(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> Result<Vec<IpAddr>, DatabaseError> {
    lock_interface_for_deletion(&mut *txn, interface_id).await?;
    let query = "UPDATE machine_interface_addresses
        SET interface_id = NULL
        WHERE interface_id = $1 AND reserved_by_mac IS NOT NULL
        RETURNING address";
    sqlx::query_scalar(query)
        .bind(interface_id)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Re-own a parked reservation for `mac` in `family` by attaching it to a newly
/// ingested interface.
///
/// The reservation keeps its MAC marker so it stays preserved across future
/// teardowns. Callers must confirm the parked address is compatible with the
/// interface's selected segment before restoring it. Returns the restored
/// address if a parked reservation existed for the MAC and family.
pub async fn restore_reserved(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    mac_address: MacAddress,
    family: IpAddressFamily,
) -> Result<Option<IpAddr>, DatabaseError> {
    let query = "UPDATE machine_interface_addresses
        SET interface_id = $1
        WHERE reserved_by_mac = $2::macaddr
          AND family(address) = $3
          AND interface_id IS NULL
        RETURNING address";
    sqlx::query_scalar(query)
        .bind(interface_id)
        .bind(mac_address)
        .bind(family.pg_family())
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Lock this MAC's parked family before deciding whether to restore or release
/// it. Callers hold segment locks first and retain this row lock through the
/// replacement assignment, so a failed allocation cannot lose the reservation.
pub(crate) async fn lock_parked_address(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    family: IpAddressFamily,
) -> Result<Option<IpAddr>, DatabaseError> {
    let query = "SELECT address FROM machine_interface_addresses
        WHERE reserved_by_mac = $1::macaddr AND family(address) = $2
          AND interface_id IS NULL FOR UPDATE";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(family.pg_family())
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// List parked reservations, optionally narrowed to one MAC and/or address.
///
/// Only parked rows are returned (`interface_id IS NULL`); active interface
/// addresses never appear. Ordered by MAC then family then address for a
/// deterministic operator listing.
pub async fn find_reserved(
    conn: impl DbReader<'_>,
    mac_address: Option<MacAddress>,
    address: Option<IpAddr>,
) -> Result<Vec<ReservedAddress>, DatabaseError> {
    let query = "SELECT address, reserved_by_mac, allocation_type
        FROM machine_interface_addresses
        WHERE interface_id IS NULL AND reserved_by_mac IS NOT NULL
          AND ($1::macaddr IS NULL OR reserved_by_mac = $1::macaddr)
          AND ($2::inet IS NULL OR address = $2::inet)
        ORDER BY reserved_by_mac, family(address), address";
    sqlx::query_as(query)
        .bind(mac_address)
        .bind(address)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Interface addresses and parked MAC reservations own their IP until release.
/// A DUID lease owns it only until expiry, even if its row awaits cleanup.
pub(crate) async fn is_owned(
    conn: impl DbReader<'_>,
    address: IpAddr,
) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS (SELECT 1 FROM machine_interface_addresses
        WHERE address = $1::inet AND (duid_expires_at IS NULL OR duid_expires_at > statement_timestamp()))";
    sqlx::query_scalar(query)
        .bind(address)
        .fetch_one(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// List the addresses (ids) of parked reservations matching the filter.
///
/// The address is the stable id used to page a listing: callers fetch the full
/// rows in bounded chunks via [`find_reserved_by_ids`]. Only parked rows
/// (`interface_id IS NULL`) are returned, ordered by MAC then family then
/// address so the paged listing is deterministic.
pub async fn find_reserved_ids(
    conn: impl DbReader<'_>,
    mac_address: Option<MacAddress>,
    address: Option<IpAddr>,
) -> Result<Vec<IpAddr>, DatabaseError> {
    let query = "SELECT address
        FROM machine_interface_addresses
        WHERE interface_id IS NULL AND reserved_by_mac IS NOT NULL
          AND ($1::macaddr IS NULL OR reserved_by_mac = $1::macaddr)
          AND ($2::inet IS NULL OR address = $2::inet)
        ORDER BY reserved_by_mac, family(address), address";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(address)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Fetch full parked reservations for a page of address ids.
///
/// Only parked rows (`interface_id IS NULL`) are returned, so an id that has
/// since been re-owned or released is silently dropped. Ordered by MAC then
/// family then address to match [`find_reserved_ids`].
pub async fn find_reserved_by_ids(
    conn: impl DbReader<'_>,
    addresses: &[IpAddr],
) -> Result<Vec<ReservedAddress>, DatabaseError> {
    let query = "SELECT address, reserved_by_mac, allocation_type
        FROM machine_interface_addresses
        WHERE interface_id IS NULL AND reserved_by_mac IS NOT NULL
          AND address = ANY($1)
        ORDER BY reserved_by_mac, family(address), address";
    sqlx::query_as(query)
        .bind(addresses)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Release parked reservations matching the filter, making their addresses
/// available to allocators again.
///
/// Only parked rows (`interface_id IS NULL`) are affected; active interface
/// addresses are never released. At least one of `mac_address`/`address` should
/// be supplied by callers to scope the release. Returns the released addresses.
pub async fn release_reserved(
    txn: &mut PgConnection,
    mac_address: Option<MacAddress>,
    address: Option<IpAddr>,
) -> Result<Vec<IpAddr>, DatabaseError> {
    let query = "DELETE FROM machine_interface_addresses
        WHERE interface_id IS NULL AND reserved_by_mac IS NOT NULL
          AND ($1::macaddr IS NULL OR reserved_by_mac = $1::macaddr)
          AND ($2::inet IS NULL OR address = $2::inet)
        RETURNING address";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(address)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Assign a static address to an interface. If the interface already
/// has an address for the same family, the behavior depends on its
/// allocation type:
///
/// - `Static`: the old static address is replaced.
/// - `Dhcp` or `Slaac`: the managed allocation is removed and
///   replaced with the static assignment.
///
/// A MAC-reserved allocation rejects replacement, except assigning its same
/// Static address again, which preserves the existing row and reservation marker.
///
/// Must run inside a transaction. This locks the interface before selecting an
/// address. Callers with their own address-dependent skip or conflict rules must
/// acquire that lock before reading the state used by those rules.
pub async fn assign_static(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    address: IpAddr,
) -> Result<AssignStaticResult, DatabaseError> {
    crate::machine_interface::lock_for_address_assignment(&mut *txn, interface_id).await?;
    let family = address.address_family();

    if let Some(reserved) = find_active_reserved(&mut *txn, interface_id, family).await? {
        if reserved.address == address && reserved.allocation_type == AllocationType::Static {
            // Keep the row and its marker on an idempotent assignment.
            return Ok(AssignStaticResult::ReplacedStatic);
        }
        return Err(DatabaseError::FailedPrecondition(format!(
            "address {} is preserved for MAC {}; delete the interface and explicitly release its reservation before assigning another address",
            reserved.address, reserved.reserved_by_mac,
        )));
    }
    let existing = find_allocation_type_for_family(&mut *txn, interface_id, family).await?;

    let result = match existing {
        Some(allocation_type @ (AllocationType::Dhcp | AllocationType::Slaac)) => {
            delete_by_interface_family(&mut *txn, interface_id, family, allocation_type).await?;
            AssignStaticResult::ReplacedDhcp
        }
        Some(AllocationType::Static) => {
            delete_by_interface_family(&mut *txn, interface_id, family, AllocationType::Static)
                .await?;
            AssignStaticResult::ReplacedStatic
        }
        None => AssignStaticResult::Assigned,
    };

    insert(txn, interface_id, address, AllocationType::Static).await?;

    Ok(result)
}

/// Delete an address allocation of the given type. Returns at most one owning
/// interface in a vector so callers can share the hostname-resync path with
/// MAC-scoped deletion.
///
/// If the matching allocation moves to another interface while this waits for
/// its original owner, leave it allocated and return an empty vector.
/// MAC-reserved allocations reject removal; interface teardown parks them for
/// restoration or explicit release instead.
pub async fn delete_by_address(
    txn: &mut PgConnection,
    address: IpAddr,
    allocation_type: AllocationType,
) -> Result<Vec<MachineInterfaceId>, DatabaseError> {
    delete_address_allocation(txn, address, None, allocation_type).await
}

/// Delete an address allocation for a given (ip, mac) pair, which
/// of course only actually deletes when the pair matches.
///
/// Returns the interfaces that owned the deleted allocations (normally one,
/// empty if the pair matched nothing) so callers can resync each one's hostname
/// against the authoritative deleted rows rather than a separate lookup.
/// A matching allocation moved to another interface while waiting for its
/// original owner is left allocated, returning an empty vector.
/// MAC-reserved allocations reject removal, as in [`delete_by_address`].
pub async fn delete_by_address_and_mac(
    txn: &mut PgConnection,
    address: IpAddr,
    mac_address: mac_address::MacAddress,
    allocation_type: AllocationType,
) -> Result<Vec<MachineInterfaceId>, DatabaseError> {
    delete_address_allocation(txn, address, Some(mac_address), allocation_type).await
}

async fn delete_address_allocation(
    txn: &mut PgConnection,
    address: IpAddr,
    mac_address: Option<MacAddress>,
    allocation_type: AllocationType,
) -> Result<Vec<MachineInterfaceId>, DatabaseError> {
    let query = "SELECT mi.id
        FROM machine_interfaces mi
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mia.address = $1::inet
          AND mia.allocation_type = $2
          AND mia.reserved_by_mac IS NULL
          AND ($3::macaddr IS NULL OR mi.mac_address = $3::macaddr)
        FOR UPDATE OF mi";
    let Some(interface_id) = sqlx::query_scalar::<_, MachineInterfaceId>(query)
        .bind(address)
        .bind(allocation_type)
        .bind(mac_address)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
    else {
        return Ok(Vec::new());
    };

    // Read again after the parent lock, but keep the selected owner. An
    // address moved to another interface while we waited must survive.
    let removed =
        delete_by_interface_and_address(txn, interface_id, address, allocation_type).await?;
    Ok(removed.then_some(interface_id).into_iter().collect())
}

/// Check whether an interface has any address assigned for the
/// given address family.
///
/// This is used by the DHCPDISCOVER flow to decide whether to
/// re-allocate after a lease expiration. If the interface still
/// has an address for the family (static or DHCP), no re-allocation
// is needed.
pub async fn has_address_for_family(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS(SELECT 1 FROM machine_interface_addresses WHERE interface_id = $1 AND family(address) = $2)";
    sqlx::query_scalar(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Row shape for [`find_by_address`]: interface identity, association, role, owning segment, and
/// how the address was assigned (DHCP vs static / operator-configured).
#[derive(Debug, FromRow)]
pub struct MachineInterfaceSearchResult {
    pub id: MachineInterfaceId,
    pub machine_id: Option<MachineId>,
    pub switch_id: Option<SwitchId>,
    pub interface_type: InterfaceType,
    pub mac_address: MacAddress,
    pub segment_id: NetworkSegmentId,
    pub name: String,
    pub network_segment_type: NetworkSegmentType,
    pub allocation_type: AllocationType,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::TransactionVending as _;

    /// Creates an addressless interface for address-ownership tests.
    async fn create_test_interface(
        txn: &mut PgConnection,
        segment_id: NetworkSegmentId,
        mac_address: MacAddress,
        hostname: &str,
    ) -> Result<MachineInterfaceId, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                (segment_id, mac_address, primary_interface, hostname)
             VALUES ($1, $2, false, $3)
             RETURNING id",
        )
        .bind(segment_id)
        .bind(mac_address)
        .bind(hostname)
        .fetch_one(txn)
        .await
    }

    /// Races one address insert in its own transaction.
    async fn insert_after_barrier(
        pool: &sqlx::PgPool,
        barrier: Arc<tokio::sync::Barrier>,
        interface_id: MachineInterfaceId,
        address: IpAddr,
        allocation_type: AllocationType,
    ) -> Result<(), DatabaseError> {
        barrier.wait().await;
        let mut txn = pool.txn_begin().await?;

        match insert(txn.as_pgconn(), interface_id, address, allocation_type).await {
            Ok(()) => txn.commit().await,
            Err(error) => {
                txn.rollback().await?;
                Err(error)
            }
        }
    }

    async fn wait_for_interface_lock(
        pool: &sqlx::PgPool,
        holder_pid: i32,
        waiter_pid: i32,
    ) -> Result<(), sqlx::Error> {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity
                    WHERE pid = $2
                      AND $1 = ANY(pg_blocking_pids(pid))
                      AND strpos(lower(query), 'from machine_interfaces') > 0
                      AND strpos(lower(query), 'for update') > 0
                )",
            )
            .bind(holder_pid)
            .bind(waiter_pid)
            .fetch_one(pool)
            .await?;
            if blocked {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Verifies the new SLAAC allocation type survives a database round trip.
    #[crate::sqlx_test]
    async fn slaac_allocation_type_round_trips(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        // Create the minimal segment and interface rows needed to own an address.
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version) VALUES ($1, 'V1-T0') RETURNING id",
        )
        .bind("slaac-roundtrip")
        .fetch_one(txn.as_mut())
        .await?;
        let interface_id: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces (segment_id, mac_address, primary_interface, hostname)
             VALUES ($1, $2::macaddr, true, 'slaac-roundtrip') RETURNING id",
        )
        .bind(segment_id)
        .bind("02:00:00:00:00:01")
        .fetch_one(txn.as_mut())
        .await?;

        // Insert a SLAAC allocation through the public helper and read it back.
        insert(
            txn.as_mut(),
            interface_id,
            "2001:db8::10".parse()?,
            AllocationType::Slaac,
        )
        .await?;
        let addresses = find_for_interface(txn.as_mut(), interface_id).await?;

        // Verify the persisted row preserved the new allocation type.
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].allocation_type, AllocationType::Slaac);

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn static_assignment_rechecks_slaac_after_waiting(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('static-after-slaac', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *setup)
        .await?;
        let interface_id = create_test_interface(
            &mut setup,
            segment_id,
            "02:00:00:00:00:15".parse()?,
            "static-after-slaac",
        )
        .await?;
        setup.commit().await?;

        let mut holder = pool.txn_begin().await?;
        sqlx::query("SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE")
            .bind(interface_id)
            .fetch_one(&mut *holder)
            .await?;
        insert(
            &mut holder,
            interface_id,
            "2001:db8::15".parse()?,
            AllocationType::Slaac,
        )
        .await?;
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        let mut waiter = pool.txn_begin().await?;
        let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *waiter)
            .await?;
        let static_address: IpAddr = "2001:db8::16".parse()?;

        // The SLAAC row is uncommitted when static assignment starts. Wait for
        // PostgreSQL to confirm the blocked writer before making it visible.
        let assign_address = async {
            let result = assign_static(&mut waiter, interface_id, static_address).await?;
            waiter.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(result)
        };
        let commit_observation = async {
            wait_for_interface_lock(&pool, holder_pid, waiter_pid).await?;
            holder.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (assignment, observation) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(assign_address, commit_observation)
        })
        .await?;
        observation?;
        assert_eq!(assignment?, AssignStaticResult::ReplacedDhcp);

        let mut connection = pool.acquire().await?;
        let addresses = find_for_interface(&mut *connection, interface_id).await?;
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].address, static_address);
        assert_eq!(addresses[0].allocation_type, AllocationType::Static);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn address_deletion_preserves_owner_changed_while_waiting(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('expiry-after-owner-move', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *setup)
        .await?;
        let source_interface_id = create_test_interface(
            &mut setup,
            segment_id,
            "02:00:00:00:00:16".parse()?,
            "expiry-source",
        )
        .await?;
        let destination_interface_id = create_test_interface(
            &mut setup,
            segment_id,
            "02:00:00:00:00:17".parse()?,
            "expiry-destination",
        )
        .await?;
        let address: IpAddr = "2001:db8::20".parse()?;
        insert(
            &mut setup,
            source_interface_id,
            address,
            AllocationType::Dhcp,
        )
        .await?;
        setup.commit().await?;

        let mut holder = pool.txn_begin().await?;
        let mut interface_ids = [source_interface_id, destination_interface_id];
        interface_ids.sort();
        for interface_id in interface_ids {
            sqlx::query("SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE")
                .bind(interface_id)
                .fetch_one(&mut *holder)
                .await?;
        }
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        let mut waiter = pool.txn_begin().await?;
        let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *waiter)
            .await?;

        let expire_address = async {
            let deleted = delete_by_address(&mut waiter, address, AllocationType::Dhcp).await?;
            waiter.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(deleted)
        };
        let move_address = async {
            wait_for_interface_lock(&pool, holder_pid, waiter_pid).await?;
            // Admin reconciliation can move an existing DHCP row between
            // interfaces. Expiry must not follow it to its new owner.
            let moved = sqlx::query(
                "UPDATE machine_interface_addresses SET interface_id = $1
                 WHERE interface_id = $2 AND address = $3::inet AND allocation_type = 'dhcp'",
            )
            .bind(destination_interface_id)
            .bind(source_interface_id)
            .bind(address)
            .execute(&mut *holder)
            .await?;
            assert_eq!(moved.rows_affected(), 1);
            holder.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (deletion, movement) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(expire_address, move_address)
        })
        .await?;
        movement?;
        assert!(deletion?.is_empty());

        let mut connection = pool.acquire().await?;
        assert!(
            find_for_interface(&mut *connection, source_interface_id)
                .await?
                .is_empty()
        );
        let addresses = find_for_interface(&mut *connection, destination_interface_id).await?;
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].address, address);
        assert_eq!(addresses[0].allocation_type, AllocationType::Dhcp);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn static_removal_preserves_replacement_after_waiting(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('static-removal-after-replacement', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *setup)
        .await?;
        let interface_id = create_test_interface(
            &mut setup,
            segment_id,
            "02:00:00:00:00:18".parse()?,
            "static-removal-after-replacement",
        )
        .await?;
        let original_address: IpAddr = "2001:db8::30".parse()?;
        let replacement_address: IpAddr = "2001:db8::31".parse()?;
        insert(
            &mut setup,
            interface_id,
            original_address,
            AllocationType::Static,
        )
        .await?;
        setup.commit().await?;

        let mut holder = pool.txn_begin().await?;
        sqlx::query("SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE")
            .bind(interface_id)
            .fetch_one(&mut *holder)
            .await?;
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        let mut waiter = pool.txn_begin().await?;
        let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *waiter)
            .await?;

        let remove_address = async {
            let deleted = delete_by_interface_and_address(
                &mut waiter,
                interface_id,
                original_address,
                AllocationType::Static,
            )
            .await?;
            waiter.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(deleted)
        };
        let replace_address = async {
            wait_for_interface_lock(&pool, holder_pid, waiter_pid).await?;
            let result = assign_static(&mut holder, interface_id, replacement_address).await?;
            holder.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(result)
        };
        let (removal, replacement) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(remove_address, replace_address)
        })
        .await?;
        assert_eq!(replacement?, AssignStaticResult::ReplacedStatic);
        assert!(!removal?);

        let mut connection = pool.acquire().await?;
        let addresses = find_for_interface(&mut *connection, interface_id).await?;
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].address, replacement_address);
        assert_eq!(addresses[0].allocation_type, AllocationType::Static);
        Ok(())
    }

    /// Verifies that concurrent inserts leave one owner and conflicts stay actionable.
    #[crate::sqlx_test]
    async fn concurrent_inserts_keep_one_address_owner(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup_txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('address-owner-race', 'V1-T0')
             RETURNING id",
        )
        .fetch_one(&mut *setup_txn)
        .await?;
        let first_mac: MacAddress = "02:00:00:00:00:11".parse()?;
        let second_mac: MacAddress = "02:00:00:00:00:12".parse()?;
        let first_interface_id = create_test_interface(
            &mut setup_txn,
            segment_id,
            first_mac,
            "address-owner-race-first",
        )
        .await?;
        let second_interface_id = create_test_interface(
            &mut setup_txn,
            segment_id,
            second_mac,
            "address-owner-race-second",
        )
        .await?;
        setup_txn.commit().await?;

        let address: IpAddr = "192.0.2.10".parse()?;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (first_result, second_result) = tokio::join!(
            insert_after_barrier(
                &pool,
                barrier.clone(),
                first_interface_id,
                address,
                AllocationType::Static,
            ),
            insert_after_barrier(
                &pool,
                barrier,
                second_interface_id,
                address,
                AllocationType::Static,
            ),
        );

        let (owner_id, owner_mac, conflict) = match (first_result, second_result) {
            (Ok(()), Err(error)) => (first_interface_id, first_mac, error),
            (Err(error), Ok(())) => (second_interface_id, second_mac, error),
            results => panic!("expected one address owner and one conflict, got {results:?}"),
        };
        match conflict {
            DatabaseError::AddressAlreadyInUse(AddressAlreadyInUseError {
                address: conflict_address,
                mac_address: conflict_mac,
                segment_id: conflict_segment_id,
                interface_id: conflict_interface_id,
            }) => {
                assert_eq!(conflict_address, address);
                assert_eq!(conflict_mac, owner_mac);
                assert_eq!(conflict_segment_id, Some(segment_id));
                assert_eq!(conflict_interface_id, Some(owner_id));
            }
            error => panic!("expected an address-in-use error, got {error:?}"),
        }

        let owner_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM machine_interface_addresses WHERE address = $1::inet",
        )
        .bind(address)
        .fetch_one(&pool)
        .await?;
        assert_eq!(owner_count, 1);

        // Concurrent observations of the same SLAAC address for one interface
        // are replays of the same ownership claim, so both callers succeed.
        let slaac_address: IpAddr = "2001:db8::10".parse()?;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let (first_result, second_result) = tokio::join!(
            insert_after_barrier(
                &pool,
                barrier.clone(),
                first_interface_id,
                slaac_address,
                AllocationType::Slaac,
            ),
            insert_after_barrier(
                &pool,
                barrier,
                first_interface_id,
                slaac_address,
                AllocationType::Slaac,
            ),
        );
        first_result?;
        second_result?;

        let slaac_owner_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM machine_interface_addresses WHERE address = $1::inet",
        )
        .bind(slaac_address)
        .fetch_one(&pool)
        .await?;
        assert_eq!(slaac_owner_count, 1);

        Ok(())
    }

    /// Verifies that a second address in the same family is rejected.
    #[crate::sqlx_test]
    async fn insert_rejects_another_address_in_the_same_family(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('address-family-conflict', 'V1-T0')
             RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let interface_id = create_test_interface(
            &mut txn,
            segment_id,
            "02:00:00:00:00:14".parse()?,
            "address-family-conflict",
        )
        .await?;
        let existing_address: IpAddr = "2001:db8::10".parse()?;
        insert(
            &mut txn,
            interface_id,
            existing_address,
            AllocationType::Slaac,
        )
        .await?;

        let requested_address: IpAddr = "2001:db8::11".parse()?;
        let error = insert(
            &mut txn,
            interface_id,
            requested_address,
            AllocationType::Slaac,
        )
        .await
        .expect_err("a second IPv6 address on the same interface should be rejected");
        match error {
            DatabaseError::FailedPrecondition(message) => {
                assert!(
                    message.contains(&format!("already has address {existing_address}")),
                    "{message}"
                );
                assert!(
                    message.contains(&requested_address.to_string()),
                    "{message}"
                );
            }
            error => panic!("expected a failed-precondition error, got {error:?}"),
        }

        txn.rollback().await?;
        Ok(())
    }

    /// Verifies that masked network values cannot bypass address ownership.
    #[crate::sqlx_test]
    async fn machine_interface_addresses_require_host_form(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('host-addresses-only', 'V1-T0')
             RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let interface_id = create_test_interface(
            &mut txn,
            segment_id,
            "02:00:00:00:00:13".parse()?,
            "host-addresses-only",
        )
        .await?;

        let error = sqlx::query(
            "INSERT INTO machine_interface_addresses (interface_id, address)
             VALUES ($1, '192.0.2.20/24'::inet)",
        )
        .bind(interface_id)
        .execute(&mut *txn)
        .await
        .expect_err("a machine-interface address with a network mask should be rejected");
        match error {
            sqlx::Error::Database(error) => assert_eq!(
                error.constraint(),
                Some("machine_interface_addresses_host_address_check"),
            ),
            error => panic!("expected a check-constraint error, got {error:?}"),
        }

        txn.rollback().await?;
        Ok(())
    }

    /// Old-shaped inserts that predate the reserved column keep working: an
    /// interface-owned row needs no `reserved_by_mac`, and `allocation_type`
    /// still defaults to `dhcp`.
    #[crate::sqlx_test]
    async fn active_interface_rows_insert_without_reserved_column(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('legacy-active-insert', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let interface_id =
            create_test_interface(&mut txn, segment_id, "02:00:00:00:00:20".parse()?, "legacy")
                .await?;

        // Old two-column shape (no allocation_type, no reserved_by_mac).
        sqlx::query(
            "INSERT INTO machine_interface_addresses (interface_id, address)
             VALUES ($1, '192.0.2.51'::inet)",
        )
        .bind(interface_id)
        .execute(&mut *txn)
        .await?;

        let addresses = find_for_interface(&mut txn, interface_id).await?;
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].allocation_type, AllocationType::Dhcp);

        txn.rollback().await?;
        Ok(())
    }

    /// A row that names neither an active interface nor a reserved MAC has no
    /// owner and is rejected by the ownership check.
    #[crate::sqlx_test]
    async fn ownerless_unreserved_row_rejected(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let error = sqlx::query(
            "INSERT INTO machine_interface_addresses (address, allocation_type)
             VALUES ('192.0.2.52'::inet, 'static')",
        )
        .execute(&mut *txn)
        .await
        .expect_err("an address with no interface and no reserved MAC should be rejected");
        match error {
            sqlx::Error::Database(error) => assert_eq!(
                error.constraint(),
                Some("machine_interface_addresses_owner_check"),
            ),
            error => panic!("expected a check-constraint error, got {error:?}"),
        }

        txn.rollback().await?;
        Ok(())
    }

    /// A reservation persists with no interface row, still reserves its address
    /// against allocators, and stays out of active-interface and discovery-style
    /// joins.
    #[crate::sqlx_test]
    async fn reserved_address_persists_without_interface(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let reserved_mac: MacAddress = "02:00:00:00:00:21".parse()?;
        let address: IpAddr = "192.0.2.53".parse()?;
        insert_reserved(&mut txn, reserved_mac, address, AllocationType::Static).await?;

        // Re-inserting the identical reservation is idempotent.
        insert_reserved(&mut txn, reserved_mac, address, AllocationType::Static).await?;

        // It reserves the address against the address-keyed allocator set.
        let owner_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM machine_interface_addresses WHERE address = $1::inet",
        )
        .bind(address)
        .fetch_one(&mut *txn)
        .await?;
        assert_eq!(owner_count, 1);

        // It is invisible to active-interface lookups and discovery-style joins.
        assert!(find_by_address(txn.as_mut(), address).await?.is_none());
        let active_join: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM machine_interface_addresses mia
             JOIN machine_interfaces mi ON mi.id = mia.interface_id
             WHERE mia.address = $1::inet",
        )
        .bind(address)
        .fetch_one(&mut *txn)
        .await?;
        assert_eq!(active_join, 0);

        // Conflict handling can still name the reserved MAC owner.
        let owner = find_address_owner(&mut txn, address)
            .await?
            .expect("reserved owner should be found");
        assert_eq!(owner.interface_id, None);
        assert_eq!(owner.mac_address, Some(reserved_mac));
        assert_eq!(owner.segment_id, None);

        txn.rollback().await?;
        Ok(())
    }

    /// A MAC may hold at most one reservation per address family.
    #[crate::sqlx_test]
    async fn duplicate_reservation_for_mac_family_rejected(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let reserved_mac: MacAddress = "02:00:00:00:00:22".parse()?;
        insert_reserved(
            &mut txn,
            reserved_mac,
            "192.0.2.54".parse()?,
            AllocationType::Static,
        )
        .await?;

        let error = insert_reserved(
            &mut txn,
            reserved_mac,
            "192.0.2.55".parse()?,
            AllocationType::Static,
        )
        .await
        .expect_err("a second reserved IPv4 address for the same MAC should be rejected");
        match error {
            DatabaseError::FailedPrecondition(message) => {
                assert!(message.contains("192.0.2.54"), "{message}");
                assert!(message.contains(&reserved_mac.to_string()), "{message}");
            }
            error => panic!("expected a failed-precondition error, got {error:?}"),
        }

        // A different family for the same MAC is allowed.
        insert_reserved(
            &mut txn,
            reserved_mac,
            "2001:db8::54".parse()?,
            AllocationType::Static,
        )
        .await?;

        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn duid_ownership_migration_preserves_active_and_parked_assignments(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE machine_interface_addresses
            DROP CONSTRAINT machine_interface_addresses_owner_check, DROP COLUMN duid_segment_id,
            DROP COLUMN duid, DROP COLUMN iaid, DROP COLUMN duid_expires_at,
            ADD CONSTRAINT machine_interface_addresses_owner_check
                CHECK (interface_id IS NOT NULL OR reserved_by_mac IS NOT NULL)",
        )
        .execute(&mut *txn)
        .await?;
        let segment: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
            VALUES ('duid-migration', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let mac: MacAddress = "02:00:00:00:00:26".parse()?;
        let interface = create_test_interface(&mut txn, segment, mac, "migration").await?;
        sqlx::query(
            "INSERT INTO machine_interface_addresses(interface_id, address, reserved_by_mac)
            VALUES ($1, '2001:db8::1', $2), (NULL, '2001:db8::2', '02:00:00:00:00:27')",
        )
        .bind(interface)
        .bind(mac)
        .execute(&mut *txn)
        .await?;
        sqlx::raw_sql(include_str!(
            "../migrations/20261201172500_dhcpv6_duid_ownership.sql"
        ))
        .execute(&mut *txn)
        .await?;
        // A running predecessor can still write its original two-column shape.
        sqlx::query("INSERT INTO machine_interface_addresses(interface_id, address) VALUES ($1, '192.0.2.1')")
            .bind(interface).execute(&mut *txn).await?;
        let preserved: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM machine_interface_addresses
            WHERE (interface_id = $1 OR reserved_by_mac = '02:00:00:00:00:27') AND duid IS NULL",
        )
        .bind(interface)
        .fetch_one(&mut *txn)
        .await?;
        assert_eq!(preserved, 3);
        txn.commit().await?;

        for (duid, reserved_mac) in [(None, None), (Some(vec![0u8, 2, 1]), Some(mac))] {
            let error = sqlx::query(
                "INSERT INTO machine_interface_addresses
                (address, duid_segment_id, duid, iaid, duid_expires_at, reserved_by_mac)
                VALUES ('2001:db8::9', $1, $2, 1, now(), $3)",
            )
            .bind(segment)
            .bind(duid)
            .bind(reserved_mac)
            .execute(&pool)
            .await
            .unwrap_err();
            assert_eq!(
                error.as_database_error().and_then(|e| e.constraint()),
                Some("machine_interface_addresses_owner_check")
            );
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn static_assignments_reclaim_only_expired_duid_leases(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('duid-static', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let mac = "02:00:00:00:00:25".parse()?;
        let interface = create_test_interface(&mut txn, segment_id, mac, "duid-static").await?;
        let active = "2001:db8::10".parse()?;
        let parked = "2001:db8::11".parse()?;
        for (iaid, address) in [(0i64, active), (1, parked)] {
            sqlx::query(
                "INSERT INTO machine_interface_addresses
                    (address, allocation_type, duid_segment_id, duid, iaid, duid_expires_at)
                 VALUES ($1, 'dhcp', $2, decode('000201', 'hex'), $3, now() + interval '1 hour')",
            )
            .bind(address)
            .bind(segment_id)
            .bind(iaid)
            .execute(&mut *txn)
            .await?;
        }
        assert!(matches!(
            insert(&mut txn, interface, active, AllocationType::Static).await,
            Err(DatabaseError::FailedPrecondition(_))
        ));
        assert!(matches!(
            insert_reserved(&mut txn, mac, parked, AllocationType::Static).await,
            Err(DatabaseError::FailedPrecondition(_))
        ));
        let expired = sqlx::query(
            "UPDATE machine_interface_addresses SET duid_expires_at = now()
                                   WHERE duid_segment_id = $1",
        )
        .bind(segment_id)
        .execute(&mut *txn)
        .await?;
        assert_eq!(expired.rows_affected(), 2);
        insert(&mut txn, interface, active, AllocationType::Static).await?;
        insert_reserved(&mut txn, mac, parked, AllocationType::Static).await?;
        for (address, expected_interface) in [(active, Some(interface)), (parked, None)] {
            let owner = find_address_owner(&mut txn, address).await?.unwrap();
            assert_eq!(owner.interface_id, expected_interface);
            assert_eq!(owner.mac_address, Some(mac));
        }
        Ok(())
    }

    /// A reservation and an active interface cannot both own one address, in
    /// either order, and the conflict names the other owner.
    #[crate::sqlx_test]
    async fn reserved_and_active_ownership_conflict(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('reserved-active-conflict', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let interface_mac: MacAddress = "02:00:00:00:00:23".parse()?;
        let interface_id =
            create_test_interface(&mut txn, segment_id, interface_mac, "conflict-active").await?;

        // Active first, then reserved: the reserved insert reports the active
        // interface owner.
        let active_address: IpAddr = "192.0.2.56".parse()?;
        insert(
            &mut txn,
            interface_id,
            active_address,
            AllocationType::Static,
        )
        .await?;
        let reserved_mac: MacAddress = "02:00:00:00:00:24".parse()?;
        let error = insert_reserved(
            &mut txn,
            reserved_mac,
            active_address,
            AllocationType::Static,
        )
        .await
        .expect_err("reserving an actively owned address should be rejected");
        match error {
            DatabaseError::AddressAlreadyInUse(AddressAlreadyInUseError {
                address,
                mac_address,
                segment_id: conflict_segment,
                interface_id: conflict_interface,
            }) => {
                assert_eq!(address, active_address);
                assert_eq!(mac_address, interface_mac);
                assert_eq!(conflict_segment, Some(segment_id));
                assert_eq!(conflict_interface, Some(interface_id));
            }
            error => panic!("expected an address-in-use error, got {error:?}"),
        }

        // Reserved first, then active: the active insert reports the reserved
        // MAC owner with no interface id.
        let reserved_address: IpAddr = "192.0.2.57".parse()?;
        insert_reserved(
            &mut txn,
            reserved_mac,
            reserved_address,
            AllocationType::Static,
        )
        .await?;
        let error = insert(
            &mut txn,
            interface_id,
            reserved_address,
            AllocationType::Static,
        )
        .await
        .expect_err("claiming a reserved address for an interface should be rejected");
        match error {
            DatabaseError::AddressAlreadyInUse(AddressAlreadyInUseError {
                address,
                mac_address,
                segment_id: conflict_segment,
                interface_id: conflict_interface,
            }) => {
                assert_eq!(address, reserved_address);
                assert_eq!(mac_address, reserved_mac);
                assert_eq!(conflict_segment, None);
                assert_eq!(conflict_interface, None);
            }
            error => panic!("expected an address-in-use error, got {error:?}"),
        }

        txn.rollback().await?;
        Ok(())
    }

    /// The full marker-driven lifecycle: mark one family, delete the interface
    /// so the marked address parks while the unmarked one is removed, then
    /// restore the parked address onto a re-ingested interface for the same MAC.
    #[crate::sqlx_test]
    async fn mark_park_and_restore_lifecycle(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('mark-park-restore', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let mac: MacAddress = "02:00:00:00:00:30".parse()?;
        let interface_id = create_test_interface(&mut txn, segment_id, mac, "lifecycle").await?;

        let v4: IpAddr = "192.0.2.60".parse()?;
        let v6: IpAddr = "2001:db8::60".parse()?;
        insert(&mut txn, interface_id, v4, AllocationType::Static).await?;
        insert(&mut txn, interface_id, v6, AllocationType::Static).await?;

        // Mark only the IPv6 address; IPv4 stays unmarked.
        assert!(mark_reserved(&mut txn, interface_id, IpAddressFamily::Ipv6).await?);

        // Deleting the interface parks the marked IPv6 and removes the IPv4.
        crate::machine_interface::delete(&interface_id, &mut txn, false).await?;

        assert!(find_by_address(txn.as_mut(), v4).await?.is_none());
        let reserved = find_reserved(&mut txn, Some(mac), None).await?;
        assert_eq!(
            reserved,
            vec![ReservedAddress {
                address: v6,
                reserved_by_mac: mac,
                allocation_type: AllocationType::Static,
            }]
        );

        // Another MAC cannot claim the parked reservation.
        let other_segment_interface =
            create_test_interface(&mut txn, segment_id, "02:00:00:00:00:31".parse()?, "other")
                .await?;
        assert!(
            restore_reserved(
                &mut txn,
                other_segment_interface,
                "02:00:00:00:00:31".parse()?,
                IpAddressFamily::Ipv6,
            )
            .await?
            .is_none()
        );

        // The same MAC re-ingests and reclaims its parked address.
        let reingested = create_test_interface(&mut txn, segment_id, mac, "reingested").await?;
        let restored = restore_reserved(&mut txn, reingested, mac, IpAddressFamily::Ipv6).await?;
        assert_eq!(restored, Some(v6));
        assert!(find_reserved(&mut txn, Some(mac), None).await?.is_empty());
        let addresses = find_for_interface(&mut txn, reingested).await?;
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].address, v6);

        txn.rollback().await?;
        Ok(())
    }

    /// Releasing by MAC frees only that MAC's parked reservation; an active
    /// marked address on the same MAC keeps its interface and is never released.
    #[crate::sqlx_test]
    async fn release_reserved_frees_parked_addresses(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('release-parked-only', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let mac: MacAddress = "02:00:00:00:00:32".parse()?;
        let parked: IpAddr = "192.0.2.61".parse()?;
        let active: IpAddr = "2001:db8::32".parse()?;

        // Parked IPv4 reservation (no interface) and an active, marked IPv6 on the
        // same MAC (interface attached). Both carry the MAC as owner.
        insert_reserved(&mut txn, mac, parked, AllocationType::Static).await?;
        let interface_id = create_test_interface(&mut txn, segment_id, mac, "release").await?;
        insert(&mut txn, interface_id, active, AllocationType::Static).await?;
        assert!(mark_reserved(&mut txn, interface_id, IpAddressFamily::Ipv6).await?);

        // Only the parked row is a reservation; the active marked row is not.
        assert_eq!(
            find_reserved(&mut txn, None, None).await?,
            vec![ReservedAddress {
                address: parked,
                reserved_by_mac: mac,
                allocation_type: AllocationType::Static,
            }]
        );

        let released = release_reserved(&mut txn, Some(mac), None).await?;
        assert_eq!(released, vec![parked]);

        // The parked address is gone; the active IPv6 keeps its interface.
        assert!(find_reserved(&mut txn, None, None).await?.is_empty());
        assert!(find_by_address(txn.as_mut(), parked).await?.is_none());
        // find_by_address only resolves active interface addresses, so a match
        // proves the marked IPv6 still has its interface.
        let active_row = find_by_address(txn.as_mut(), active)
            .await?
            .expect("active marked address must survive a release by MAC");
        assert_eq!(active_row.id, interface_id);

        txn.rollback().await?;
        Ok(())
    }

    /// A force wipe deletes the interface and releases its marked addresses
    /// instead of parking them.
    #[crate::sqlx_test]
    async fn force_wipe_releases_marked_addresses(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('force-wipe-release', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *txn)
        .await?;
        let mac: MacAddress = "02:00:00:00:00:33".parse()?;
        let interface_id = create_test_interface(&mut txn, segment_id, mac, "wipe").await?;
        let v4: IpAddr = "192.0.2.62".parse()?;
        insert(&mut txn, interface_id, v4, AllocationType::Static).await?;
        assert!(mark_reserved(&mut txn, interface_id, IpAddressFamily::Ipv4).await?);

        crate::machine_interface::delete(&interface_id, &mut txn, true).await?;

        assert!(find_reserved(&mut txn, None, None).await?.is_empty());
        assert!(find_by_address(txn.as_mut(), v4).await?.is_none());

        txn.rollback().await?;
        Ok(())
    }

    /// A mark that races an interface teardown must serialize behind the same
    /// interface lock the teardown holds. Once the teardown commits, the mark
    /// observes the deleted interface, reports `false`, and creates no
    /// reservation, so the wiped address cannot reappear as a parked owner.
    #[crate::sqlx_test]
    async fn mark_blocks_on_concurrent_interface_deletion(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let segment_id: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version)
             VALUES ('mark-races-deletion', 'V1-T0') RETURNING id",
        )
        .fetch_one(&mut *setup)
        .await?;
        let mac: MacAddress = "02:00:00:00:00:34".parse()?;
        let interface_id = create_test_interface(&mut setup, segment_id, mac, "mark-race").await?;
        let address: IpAddr = "192.0.2.63".parse()?;
        insert(&mut setup, interface_id, address, AllocationType::Static).await?;
        setup.commit().await?;

        // The teardown holds the interface lock through its park and delete.
        let mut holder = pool.txn_begin().await?;
        crate::machine_interface::delete(&interface_id, &mut holder, false).await?;
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;

        let mut waiter = pool.txn_begin().await?;
        let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *waiter)
            .await?;

        let mark = async {
            let marked = mark_reserved(&mut waiter, interface_id, IpAddressFamily::Ipv4).await?;
            waiter.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(marked)
        };
        let teardown = async {
            wait_for_interface_lock(&pool, holder_pid, waiter_pid).await?;
            holder.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (mark_result, teardown_result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(mark, teardown)
        })
        .await?;
        teardown_result?;
        // The interface is gone, so nothing was marked.
        assert!(!mark_result?);

        let mut connection = pool.acquire().await?;
        assert!(
            find_reserved(&mut *connection, None, None)
                .await?
                .is_empty()
        );
        assert!(find_by_address(&mut *connection, address).await?.is_none());
        Ok(())
    }

    /// Active reservations survive the generic removal paths used by operator
    /// commands and lease expiry. Include a marked DHCP row: new Preserved
    /// allocations are Static, but the shipped marker supports either type.
    #[crate::sqlx_test]
    async fn preserved_active_addresses_require_interface_teardown(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version) VALUES ('protected-markers', 'V1-T0') RETURNING id",
        ).fetch_one(&mut *txn).await?;
        for (index, allocation_type) in [AllocationType::Dhcp, AllocationType::Static]
            .into_iter()
            .enumerate()
        {
            let mac: MacAddress = format!("02:00:00:00:49:{index:02x}").parse()?;
            let address: IpAddr = format!("192.0.2.{}", 10 + index).parse()?;
            let interface_id =
                create_test_interface(&mut txn, segment, mac, &format!("protected-{index}"))
                    .await?;
            insert(&mut txn, interface_id, address, allocation_type).await?;
            assert!(mark_reserved(&mut txn, interface_id, IpAddressFamily::Ipv4).await?);
            assert!(
                !delete_by_interface_family(
                    &mut txn,
                    interface_id,
                    IpAddressFamily::Ipv4,
                    allocation_type
                )
                .await?
            );
            assert!(
                !delete_by_interface_and_address(&mut txn, interface_id, address, allocation_type)
                    .await?
            );
            assert!(
                delete_by_address_and_mac(&mut txn, address, mac, allocation_type)
                    .await?
                    .is_empty()
            );
            assert!(matches!(
                assign_static(&mut txn, interface_id, "192.0.2.100".parse()?).await,
                Err(DatabaseError::FailedPrecondition(_))
            ));
            if allocation_type == AllocationType::Static {
                // Repeating the exact assignment is harmless and must not drop
                // the marker by deleting and re-inserting the same address.
                assert!(matches!(
                    assign_static(&mut txn, interface_id, address).await?,
                    AssignStaticResult::ReplacedStatic
                ));
            }
            let persisted = find_for_interface(&mut txn, interface_id).await?;
            assert_eq!(persisted.len(), 1);
            assert_eq!(persisted[0].address, address);
            assert_eq!(persisted[0].allocation_type, allocation_type);
            assert_eq!(persisted[0].reserved_by_mac, Some(mac));
        }
        txn.commit().await?;
        Ok(())
    }
}
