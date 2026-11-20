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

use carbide_network::ip::{IdentifyAddressFamily, IpAddressFamily};
use carbide_utils::redfish::BmcAccessInfo;
use carbide_uuid::domain::DomainId;
use carbide_uuid::machine::{
    AsMachineId, DpuMachineId, MachineId, MachineIdSubtypeTrait, MachineInterfaceId,
};
use carbide_uuid::network::{NetworkPrefixId, NetworkSegmentId};
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::switch::SwitchId;
use chrono::{DateTime, Utc};
use const_format::concatcp;
use ipnetwork::IpNetwork;
use itertools::Itertools;
use mac_address::MacAddress;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::allocation_type::AllocationType;
use model::expected_machine::{ExpectedInterface, ExpectedInterfaceIpAllocation};
use model::hardware_info::HardwareInfo;
use model::machine::MachineInterfaceSnapshot;
use model::machine_interface::InterfaceType;
use model::machine_interface_address::{InterfaceAssociationType, MachineInterfaceAssociation};
use model::network_prefix::NetworkPrefix;
use model::network_segment::{AllocationStrategy, NetworkSegment, NetworkSegmentType};
use model::predicted_machine_interface::{NewPredictedMachineInterface, PredictedMachineInterface};
use sqlx::{FromRow, PgConnection};

use super::{ColumnInfo, FilterableQueryBuilder, ObjectColumnFilter};
use crate::db_read::DbReader;
use crate::host_naming::{self, NamingContext};
use crate::ip_allocator::{IpAllocator, UsedIpResolver};
use crate::machine_interface_address::{self, AddressAlreadyInUseError};
use crate::{DatabaseError, DatabaseResult, Transaction, network_segment as db_network_segment};

const SQL_VIOLATION_DUPLICATE_MAC: &str = "machine_interfaces_segment_id_mac_address_key";
const SQL_VIOLATION_ONE_PRIMARY_INTERFACE: &str = "one_primary_interface_per_machine";
const SQL_VIOLATION_MAX_ONE_ASSOCIATION: &str = "chk_max_one_association";
// Savepoint attempts per segment after ownership or FQDN conflicts, or per family
// recovery after an ownership race. Each retry can repeat the full candidate scan.
// Candidate lock contention skips retries on the same segment.
const HOST_ALLOCATION_MAX_ATTEMPTS: usize = 128;
// Candidate batches per prefix per attempt, advancing past each fully locked batch.
const HOST_CANDIDATE_MAX_SCANS: usize = 128;
const HOST_CANDIDATE_BATCH_SIZE: usize = 32;

pub struct UsedAdminNetworkIpResolver {
    pub segment_id: NetworkSegmentId,
}

#[derive(Debug)]
struct AdminInterfaceForReconcile {
    id: MachineInterfaceId,
    segment_id: NetworkSegmentId,
    hostname: String,
    domain_id: Option<DomainId>,
    primary_interface: bool,
    is_dpu_backed_host_link: bool,
    mac_address: MacAddress,
    addresses: Vec<AdminLinkAddress>,
}

#[derive(Debug, Clone, Copy)]
struct AdminLinkAddress {
    address: IpAddr,
    movable_dhcp: bool,
}

#[derive(FromRow)]
struct AdminInterfaceForReconcileRow {
    id: MachineInterfaceId,
    segment_id: NetworkSegmentId,
    hostname: String,
    domain_id: Option<DomainId>,
    primary_interface: bool,
    is_dpu_backed_host_link: bool,
    mac_address: MacAddress,
    address: Option<IpAddr>,
    movable_dhcp: bool,
}

#[derive(Clone, Copy)]
pub struct IdColumn;
impl ColumnInfo<'_> for IdColumn {
    type TableType = MachineInterfaceSnapshot;
    type ColumnType = MachineInterfaceId;
    fn column_name(&self) -> &'static str {
        "id"
    }
}

mod collection;
pub use collection::MachineInterfaces;

mod host_address_candidates;

#[cfg(test)]
mod allocation_benchmark;
#[cfg(test)]
mod ip_allocator;
#[cfg(test)]
mod test_allocation_removal;
#[cfg(test)]
mod test_dpu_oob_interface;
#[cfg(test)]
mod test_duplicate_mac;
#[cfg(test)]
mod test_explicit_columns;
#[cfg(test)]
mod tests;

/// Count unowned addresses eligible for host allocation across the full prefix.
/// Candidate locks held by other transactions do not reduce this snapshot.
pub(crate) fn num_free_host_addresses(
    prefix: &NetworkPrefix,
    used_ips: &[IpAddr],
) -> DatabaseResult<u128> {
    // Accounting rejects negative stored counts even though IPv4 allocation
    // clamps them to its minimum reservation. Preserve both behaviors here.
    if prefix.num_reserved < 0 {
        return Err(DatabaseError::internal(format!(
            "network prefix {} has negative reservation count {}",
            prefix.id, prefix.num_reserved
        )));
    }
    Ok(host_address_candidates::HostAddressCandidates::new(prefix)?.num_free(used_ips))
}

#[derive(Clone, Copy)]
pub struct MacAddressColumn;
impl ColumnInfo<'_> for MacAddressColumn {
    type TableType = MachineInterfaceSnapshot;
    type ColumnType = MacAddress;
    fn column_name(&self) -> &'static str {
        "mac_address"
    }
}

#[derive(Clone, Copy)]
pub struct MachineIdColumn;

impl ColumnInfo<'_> for MachineIdColumn {
    type TableType = MachineInterfaceSnapshot;
    type ColumnType = MachineId;
    fn column_name(&self) -> &'static str {
        "machine_id"
    }
}

#[derive(Clone, Copy)]
pub struct PowerShelfIdColumn;

impl ColumnInfo<'_> for PowerShelfIdColumn {
    type TableType = MachineInterfaceSnapshot;
    type ColumnType = PowerShelfId;
    fn column_name(&self) -> &'static str {
        "power_shelf_id"
    }
}

#[derive(Clone, Copy)]
pub struct SwitchIdColumn;

impl ColumnInfo<'_> for SwitchIdColumn {
    type TableType = MachineInterfaceSnapshot;
    type ColumnType = SwitchId;
    fn column_name(&self) -> &'static str {
        "switch_id"
    }
}

/// A denormalized view on machine_interfaces that aggregates the addresses and vendors using
/// JSON_AGG. This query is also used by machines.rs as a subquery when collecting machine
/// snapshots.
macro_rules! machine_interface_snapshot_query {
    () => {
        r#"
    SELECT
        mi.id, mi.attached_dpu_machine_id, mi.machine_id, mi.segment_id,
        mi.domain_id, mi.hostname, mi.interface_type, mi.mac_address, mi.boot_interface_id,
        mi.primary_interface, mi.created, mi.last_dhcp, mi.power_shelf_id, mi.switch_id,
        mi.association_type,
        COALESCE(addresses_agg.json, '[]'::json) AS addresses,
        COALESCE(vendors_agg.json, '[]'::json) AS vendors,
        ns.network_segment_type
    FROM machine_interfaces mi
    JOIN network_segments ns ON ns.id = mi.segment_id
    LEFT JOIN LATERAL (
        SELECT a.interface_id,
            json_agg(a.address) AS json
        FROM machine_interface_addresses a
        WHERE a.interface_id = mi.id
        GROUP BY a.interface_id
    ) AS addresses_agg ON true
    LEFT JOIN LATERAL (
        SELECT d.machine_interface_id,
            json_agg(d.vendor_string) AS json
        FROM dhcp_entries d
        WHERE d.machine_interface_id = mi.id
        GROUP BY d.machine_interface_id
    ) AS vendors_agg ON true"#
    };
}

/// `can_apply_expected_allocation` checks whether this family has neither a
/// stateful address nor a recorded removal. SLAAC does not initialize it.
///
/// A caller that allocates after this check must hold the interface lock until
/// the allocation commits. Removal evidence starts with the updated writers;
/// addresses removed before then cannot be inferred from `last_dhcp`.
pub async fn can_apply_expected_allocation(
    conn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> DatabaseResult<bool> {
    let query = "SELECT NOT CASE $2 WHEN 4 THEN mi.ipv4_allocation_removed
                ELSE mi.ipv6_allocation_removed END
            AND NOT EXISTS (
                SELECT 1 FROM machine_interface_addresses mia
                WHERE mia.interface_id = mi.id AND family(mia.address) = $2
                    AND mia.allocation_type IN ('dhcp', 'static')
            )
        FROM machine_interfaces mi WHERE mi.id = $1";
    sqlx::query_scalar(query)
        .bind(interface_id)
        .bind(family.pg_family())
        .fetch_one(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Remember a removed stateful family while its interface still exists.
/// The caller must already hold the interface lock and must have removed or
/// moved an actual DHCP or Static address in this transaction.
pub(crate) async fn record_allocation_removal(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> DatabaseResult<()> {
    let query = match family {
        IpAddressFamily::Ipv4 => {
            "UPDATE machine_interfaces SET ipv4_allocation_removed = TRUE WHERE id = $1 AND NOT ipv4_allocation_removed"
        }
        IpAddressFamily::Ipv6 => {
            "UPDATE machine_interfaces SET ipv6_allocation_removed = TRUE WHERE id = $1 AND NOT ipv6_allocation_removed"
        }
    };
    sqlx::query(query)
        .bind(interface_id)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(query, error))
}

/// Sets current machine interface primary attribute to provided value.
pub async fn set_primary_interface(
    interface_id: &MachineInterfaceId,
    primary: bool,
    txn: &mut PgConnection,
) -> Result<MachineInterfaceId, DatabaseError> {
    // Only primary and BMC interfaces publish DNS names, so a real change here
    // changes what the zone serves. The sub-select sees the pre-update row, so
    // `changed` compares the old flag with the new one.
    let query = "UPDATE machine_interfaces SET primary_interface=$1 WHERE id=$2::uuid
                 RETURNING id,
                     (SELECT primary_interface FROM machine_interfaces WHERE id=$2::uuid)
                         IS DISTINCT FROM primary_interface AS changed";
    let (id, changed): (MachineInterfaceId, bool) = sqlx::query_as(query)
        .bind(primary)
        .bind(*interface_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if changed {
        crate::dns::domain::bump_serial_for_interface(txn, *interface_id).await?;
    }
    Ok(id)
}

/// Updates a group of primary flags and invalidates DNS for the changed rows.
pub async fn set_primary_interfaces(
    interface_ids: &[MachineInterfaceId],
    primary: bool,
    txn: &mut PgConnection,
) -> DatabaseResult<()> {
    if interface_ids.is_empty() {
        return Ok(());
    }
    let query = "UPDATE machine_interfaces SET primary_interface=$1 \
                 WHERE id=ANY($2) AND primary_interface IS DISTINCT FROM $1 RETURNING id";
    let changed: Vec<MachineInterfaceId> = sqlx::query_scalar(query)
        .bind(primary)
        .bind(interface_ids)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    crate::dns::domain::bump_serial_for_interfaces(txn, &changed).await
}

/// Associates a group of interfaces after their primary flags have been settled.
pub async fn associate_interfaces_with_machine(
    interface_ids: &[MachineInterfaceId],
    machine_id: &MachineId,
    txn: &mut PgConnection,
) -> DatabaseResult<()> {
    if interface_ids.is_empty() {
        return Ok(());
    }
    let query = "UPDATE machine_interfaces SET machine_id=$1, association_type='Machine'::association_type WHERE id=ANY($2)";
    sqlx::query(query)
        .bind(machine_id)
        .bind(interface_ids)
        .execute(txn)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(ref e)
                if e.constraint() == Some(SQL_VIOLATION_ONE_PRIMARY_INTERFACE) =>
            {
                DatabaseError::OnePrimaryInterface
            }
            sqlx::Error::Database(ref e)
                if e.constraint() == Some(SQL_VIOLATION_MAX_ONE_ASSOCIATION) =>
            {
                DatabaseError::MaxOneInterfaceAssociation
            }
            error => DatabaseError::query(query, error),
        })?;
    for id in interface_ids {
        tracing::info!(machine_interface_id = %id, %machine_id, "Migrating unowned machine_interface to managed host");
    }
    Ok(())
}

/// Clears `primary_interface` on every interface a machine currently owns.
///
/// Used when a new interface takes over as the machine's sole primary -- e.g. a
/// declared integrated host NIC promoted ahead of the DPU admin link it replaces
/// on a managed-DPU host -- so the incoming primary never collides with the outgoing
/// one on the `one_primary_interface_per_machine` index.
pub async fn demote_primary_interfaces_for_machine(
    machine_id: &MachineId,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE machine_interfaces SET primary_interface=false WHERE machine_id=$1 AND primary_interface=true";
    let demoted = sqlx::query(query)
        .bind(machine_id)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if demoted.rows_affected() > 0 {
        // A demoted primary stops publishing its names.
        crate::dns::domain::bump_serial_for_machine_interfaces(txn, machine_id).await?;
    }
    Ok(())
}

/// Whether a machine owns any interface flagged `primary_interface`, in any segment.
///
/// Lets admin-address reconciliation distinguish a genuinely broken host (no
/// primary at all) from one that legitimately boots from a non-admin primary --
/// a HostInband integrated NIC on a managed-DPU host -- whose DPU admin links are
/// then all dormant.
pub async fn machine_has_primary_interface(
    machine_id: &MachineId,
    conn: impl DbReader<'_>,
) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS(SELECT 1 FROM machine_interfaces WHERE machine_id=$1 AND primary_interface=true)";
    let (exists,): (bool,) = sqlx::query_as(query)
        .bind(machine_id)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(exists)
}

/// Whether any interface row with `mac_address` belongs to a machine.
///
/// Lets DPU discovery tell a reattach of its host link from an allocation
/// without loading the interface snapshots.
pub async fn mac_address_has_machine(
    db: impl DbReader<'_>,
    mac_address: MacAddress,
) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS(SELECT 1 FROM machine_interfaces WHERE mac_address = $1 AND machine_id IS NOT NULL)";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .fetch_one(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Records the vendor-native Redfish `EthernetInterface.Id` on the machine_interface
/// row(s) with the given MAC. Captured by site-explorer per exploration; callers only
/// invoke this when the id resolves from the current report, so a wiped MAC leaves the
/// last-known-good id in place.
pub async fn set_boot_interface_id(
    mac_address: MacAddress,
    boot_interface_id: &str,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE machine_interfaces SET boot_interface_id=$1 \
                 WHERE mac_address=$2 AND boot_interface_id IS DISTINCT FROM $1";
    sqlx::query(query)
        .bind(boot_interface_id)
        .bind(mac_address)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|e| DatabaseError::query(query, e))
}

pub async fn associate_interface_with_dpu_machine(
    interface_id: &MachineInterfaceId,
    dpu_machine_id: &MachineId,
    txn: &mut PgConnection,
) -> Result<MachineInterfaceId, DatabaseError> {
    let query =
        "UPDATE machine_interfaces SET attached_dpu_machine_id=$1 where id=$2::uuid RETURNING id";
    sqlx::query_as(query)
        .bind(dpu_machine_id)
        .bind(*interface_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Link an interface as the BMC of its owning entity in one statement:
/// associate it with the machine / switch / power shelf (per `association`),
/// annotate it as `Bmc`, and demote it from primary (a BMC is a management
/// interface, never the primary data interface).
///
/// Mirrors [`associate_interface_with_machine`] but additionally forces
/// `interface_type='Bmc'` and `primary_interface=false`.
pub async fn associate_bmc_interface(
    interface_id: &MachineInterfaceId,
    association: MachineInterfaceAssociation,
    txn: &mut PgConnection,
) -> DatabaseResult<MachineInterfaceId> {
    let (query, statement) = match association {
        MachineInterfaceAssociation::Machine(id) => {
            let query = "UPDATE machine_interfaces SET machine_id=$1, association_type=$2::association_type, \
             interface_type='Bmc'::interface_type, primary_interface=false \
             WHERE id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("Machine"))
        }
        MachineInterfaceAssociation::Switch(id) => {
            let query = "UPDATE machine_interfaces SET switch_id=$1, association_type=$2::association_type, \
             interface_type='Bmc'::interface_type, primary_interface=false \
             WHERE id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("Switch"))
        }
        MachineInterfaceAssociation::PowerShelf(id) => {
            let query = "UPDATE machine_interfaces SET power_shelf_id=$1, association_type=$2::association_type, \
             interface_type='Bmc'::interface_type, primary_interface=false \
             WHERE id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("PowerShelf"))
        }
    };
    // `primary_interface` is always forced to false here, so the one-primary
    // constraint cannot fire -- only the single-association one is relevant.
    statement
        .bind(*interface_id)
        .fetch_one(txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::Database(e)
                if e.constraint() == Some(SQL_VIOLATION_MAX_ONE_ASSOCIATION) =>
            {
                DatabaseError::MaxOneInterfaceAssociation
            }
            _ => DatabaseError::query(query, err),
        })
}

pub async fn set_interface_type(
    interface_id: &MachineInterfaceId,
    interface_type: InterfaceType,
    txn: &mut PgConnection,
) -> DatabaseResult<MachineInterfaceId> {
    // Only primary and BMC interfaces publish DNS names, so a real change here
    // changes what the zone serves. The sub-select sees the pre-update row, so
    // `changed` compares the old type with the new one.
    let query = "UPDATE machine_interfaces SET interface_type=$1 WHERE id=$2::uuid
                 RETURNING id,
                     (SELECT interface_type FROM machine_interfaces WHERE id=$2::uuid)
                         IS DISTINCT FROM interface_type AS changed";
    let (id, changed): (MachineInterfaceId, bool) = sqlx::query_as(query)
        .bind(interface_type)
        .bind(*interface_id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if changed {
        crate::dns::domain::bump_serial_for_interface(txn, *interface_id).await?;
    }
    Ok(id)
}

pub async fn associate_interface_with_machine(
    interface_id: &MachineInterfaceId,
    association: MachineInterfaceAssociation,
    txn: &mut PgConnection,
) -> DatabaseResult<MachineInterfaceId> {
    let (query, statement) = match association {
        MachineInterfaceAssociation::Machine(id) => {
            let query = "UPDATE machine_interfaces SET machine_id=$1, association_type=$2::association_type where id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("Machine"))
        }
        MachineInterfaceAssociation::Switch(id) => {
            let query = "UPDATE machine_interfaces SET switch_id=$1, association_type=$2::association_type where id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("Switch"))
        }
        MachineInterfaceAssociation::PowerShelf(id) => {
            let query = "UPDATE machine_interfaces SET power_shelf_id=$1, association_type=$2::association_type where id=$3::uuid RETURNING id";
            (query, sqlx::query_as(query).bind(id).bind("PowerShelf"))
        }
    };
    statement
        .bind(*interface_id)
        .fetch_one(txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::Database(e)
                if e.constraint() == Some(SQL_VIOLATION_ONE_PRIMARY_INTERFACE) =>
            {
                DatabaseError::OnePrimaryInterface
            }
            sqlx::Error::Database(e)
                if e.constraint() == Some(SQL_VIOLATION_MAX_ONE_ASSOCIATION) =>
            {
                DatabaseError::MaxOneInterfaceAssociation
            }
            _ => DatabaseError::query(query, err),
        })
}

pub async fn find_by_mac_address(
    txn: impl DbReader<'_>,
    macaddr: MacAddress,
) -> Result<Vec<MachineInterfaceSnapshot>, DatabaseError> {
    find_by(txn, ObjectColumnFilter::One(MacAddressColumn, &macaddr)).await
}

/// Lock a physical BMC's interface rows before coordinating its IP aliases.
/// Callers retain these locks through the dependent preingestion or ingestion writes.
pub async fn find_by_mac_address_for_update(
    txn: &mut PgConnection,
    mac_address: MacAddress,
) -> Result<Vec<MachineInterfaceSnapshot>, DatabaseError> {
    let query = "SELECT id FROM machine_interfaces WHERE mac_address = $1 ORDER BY id FOR UPDATE";
    sqlx::query(query)
        .bind(mac_address)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    find_by_mac_address(txn, mac_address).await
}

/// Loads all interface rows for report MACs, including unowned and BMC rows.
pub async fn find_by_mac_addresses(
    db: impl DbReader<'_>,
    mac_addresses: &[MacAddress],
) -> DatabaseResult<Vec<MachineInterfaceSnapshot>> {
    find_by(
        db,
        ObjectColumnFilter::List(MacAddressColumn, mac_addresses),
    )
    .await
}

/// Whether a BMC/PMC address belongs to an ingested host, DPU, switch, or power shelf.
/// Interface ownership survives deletion of the explored endpoint record.
pub async fn is_bmc_ingested(db: impl DbReader<'_>, address: IpAddr) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (
        SELECT 1 FROM machine_interfaces mi
        JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
        WHERE mi.interface_type = 'Bmc'
          AND (mi.machine_id IS NOT NULL OR mi.switch_id IS NOT NULL OR mi.power_shelf_id IS NOT NULL)
          AND mia.address = $1::inet
    )";
    sqlx::query_scalar(query)
        .bind(address.to_string())
        .fetch_one(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Whether this DPU owns the OS/admin MAC. If any real interfaces are assigned,
/// all must belong to this DPU and at least one must be a data interface.
/// Read both tables in one snapshot: first DHCP can replace a prediction with
/// an assigned interface in one transaction.
pub async fn dpu_owns_oob_mac(
    db: impl DbReader<'_>,
    dpu_id: &DpuMachineId,
    mac_address: MacAddress,
) -> DatabaseResult<bool> {
    let query = "SELECT COALESCE(
        bool_and(machine_id IS NOT DISTINCT FROM $2) AND bool_or(interface_type = 'Data'),
        EXISTS (SELECT 1 FROM predicted_machine_interfaces
                WHERE mac_address = $1 AND machine_id = $2 AND expected_network_segment_type = 'underlay')
    )
    FROM machine_interfaces
    WHERE mac_address = $1
      AND (machine_id IS NOT NULL OR switch_id IS NOT NULL OR power_shelf_id IS NOT NULL)";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .bind(dpu_id.as_machine_id())
        .fetch_one(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

// Site Explorer can establish the DPU association before an interface has a
// machine owner. A DPU's own management interface is not the host-facing PF.
const DPU_SERVED_HOST_LINK: &str = "mi.attached_dpu_machine_id IS NOT NULL
    AND mi.attached_dpu_machine_id IS DISTINCT FROM mi.machine_id";

/// Find the declared MACs already known to be host admin links served by a DPU.
pub async fn find_dpu_served_host_admin_macs(
    conn: impl DbReader<'_>,
    macs: &[MacAddress],
) -> DatabaseResult<Vec<MacAddress>> {
    if macs.is_empty() {
        return Ok(Vec::new());
    }
    const QUERY: &str = concatcp!(
        "SELECT DISTINCT mi.mac_address FROM machine_interfaces mi
         JOIN network_segments ns ON ns.id = mi.segment_id
         WHERE mi.mac_address = ANY($1) AND ns.network_segment_type = 'admin' AND ",
        DPU_SERVED_HOST_LINK,
        " ORDER BY mi.mac_address"
    );
    sqlx::query_scalar(QUERY)
        .bind(macs)
        .fetch_all(conn)
        .await
        .map_err(|error| DatabaseError::query(QUERY, error))
}

/// Associates an unowned OOB interface with the supplied DPU or predicts it before DHCP.
///
/// Returns `true` when an interface is associated or a prediction is created.
/// Already-owned interfaces and matching predictions are left unchanged. A prediction
/// owned by another machine returns [`DatabaseError::AlreadyFoundError`]. All reads
/// and writes use the caller's transaction.
pub async fn ensure_dpu_oob_interface_ownership(
    txn: &mut PgConnection,
    dpu_machine_id: &MachineId,
    oob_mac_address: MacAddress,
) -> DatabaseResult<bool> {
    let interfaces = find_by_mac_address(&mut *txn, oob_mac_address).await?;

    if let Some(interface) = interfaces.first()
        && interface.machine_id.is_none()
    {
        tracing::info!(
            machine_interface_id = %interface.id,
            machine_id = %dpu_machine_id,
            "Associating machine interface with machine"
        );
        associate_interface_with_machine(
            &interface.id,
            MachineInterfaceAssociation::Machine(*dpu_machine_id),
            txn,
        )
        .await?;
        associate_interface_with_dpu_machine(&interface.id, dpu_machine_id, txn).await?;
        return Ok(true);
    }

    if interfaces.is_empty() {
        if let Some(prediction) =
            crate::predicted_machine_interface::find_by_mac_address(&mut *txn, oob_mac_address)
                .await?
        {
            if prediction.machine_id != *dpu_machine_id {
                return Err(DatabaseError::AlreadyFoundError {
                    kind: "PredictedMachineInterface",
                    id: oob_mac_address.to_string(),
                });
            }
            return Ok(false);
        }

        crate::predicted_machine_interface::create(
            NewPredictedMachineInterface {
                machine_id: dpu_machine_id,
                mac_address: oob_mac_address,
                expected_network_segment_type: NetworkSegmentType::Underlay,
                boot_interface_id: None,
                primary_interface: true,
            },
            txn,
        )
        .await?;
        tracing::info!(
            machine_id = %dpu_machine_id,
            mac_address = %oob_mac_address,
            "Created predicted DPU OOB interface"
        );
        return Ok(true);
    }

    Ok(false)
}

/// This function returns only an IP for efficiency, we don't need to fetch/deserialize the entire
/// MachineInterfaceSnapshot
pub async fn lookup_bmc_ip_by_mac_address(
    db: impl DbReader<'_>,
    mac_address: MacAddress,
) -> DatabaseResult<Vec<IpAddr>> {
    let query = r"SELECT mia.address FROM machine_interfaces mi
        INNER JOIN machine_interface_addresses mia ON (mia.interface_id = mi.id)
        WHERE mi.mac_address = $1";
    sqlx::query_scalar(query)
        .bind(mac_address)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Returns the fully qualified hostname (`hostname.domain`) for each requested
/// MAC address, using `machine_interfaces.hostname` and the associated
/// `domains.name` when present.
pub async fn find_hostnames_by_mac_addresses(
    db: impl DbReader<'_>,
    mac_addresses: &[MacAddress],
) -> DatabaseResult<HashMap<MacAddress, String>> {
    if mac_addresses.is_empty() {
        return Ok(HashMap::new());
    }

    let query = r#"
        SELECT
            mi.mac_address,
            CASE
                WHEN d.name IS NOT NULL AND d.name <> '' THEN mi.hostname || '.' || d.name
                ELSE mi.hostname
            END AS hostname
        FROM machine_interfaces mi
        LEFT JOIN domains d ON d.id = mi.domain_id
        WHERE mi.mac_address = ANY($1)
          AND mi.hostname <> ''
    "#;
    let rows: Vec<(MacAddress, String)> = sqlx::query_as(query)
        .bind(mac_addresses)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(rows
        .into_iter()
        .filter(|(_, hostname)| !hostname.is_empty())
        .collect())
}

pub async fn lookup_bmc_access_info(
    db: impl DbReader<'_>,
    ip: IpAddr,
    port: Option<u16>,
) -> DatabaseResult<BmcAccessInfo> {
    let mac_address = find_by_ip(db, ip)
        .await?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "Machine Interface",
            id: ip.to_string(),
        })?
        .mac_address;
    Ok(BmcAccessInfo {
        host: ip.to_string(),
        port,
        mac_address,
    })
}

pub async fn find_by_ip(
    txn: impl DbReader<'_>,
    ip: IpAddr,
) -> Result<Option<MachineInterfaceSnapshot>, DatabaseError> {
    static QUERY: &str = concat!(
        machine_interface_snapshot_query!(),
        r#" INNER JOIN machine_interface_addresses mia on mia.interface_id=mi.id
        WHERE mia.address = $1::inet"#,
    );
    sqlx::query_as(QUERY)
        .bind(ip)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// The interfaces holding any of `ips`, keyed by the requested address. An
/// address belongs to at most one interface, so a requested address maps to
/// one snapshot or is absent.
pub async fn find_by_ips(
    txn: impl DbReader<'_>,
    ips: &[IpAddr],
) -> Result<HashMap<IpAddr, MachineInterfaceSnapshot>, DatabaseError> {
    static QUERY: &str = concat!(
        machine_interface_snapshot_query!(),
        r#" INNER JOIN machine_interface_addresses mia on mia.interface_id=mi.id
        WHERE mia.address = ANY($1::inet[])"#,
    );
    let snapshots: Vec<MachineInterfaceSnapshot> = sqlx::query_as(QUERY)
        .bind(ips)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;
    let requested: HashSet<IpAddr> = ips.iter().copied().collect();
    let mut by_ip = HashMap::with_capacity(snapshots.len());
    for snapshot in snapshots {
        for address in snapshot
            .addresses
            .iter()
            .filter(|address| requested.contains(address))
        {
            by_ip.insert(*address, snapshot.clone());
        }
    }
    Ok(by_ip)
}

pub async fn find_all(conn: impl DbReader<'_>) -> DatabaseResult<Vec<MachineInterfaceSnapshot>> {
    find_by(conn, ObjectColumnFilter::All::<IdColumn>).await
}

pub async fn find_by_machine_ids<ID>(
    conn: impl DbReader<'_>,
    machine_ids: &[ID],
) -> Result<std::collections::HashMap<ID, Vec<MachineInterfaceSnapshot>>, DatabaseError>
where
    ID: MachineIdSubtypeTrait,
{
    use itertools::Itertools;
    Ok(find_by(
        conn,
        ObjectColumnFilter::List(
            MachineIdColumn,
            &machine_ids
                .iter()
                .map(|id| id.to_machine_id())
                .collect::<Vec<_>>(),
        ),
    )
    .await?
    .into_iter()
    .filter_map(|interface| {
        let Some(Ok(interface_id)) = interface.machine_id.map(ID::try_from) else {
            return None;
        };
        if interface.interface_type != InterfaceType::Bmc {
            Some((interface_id, interface))
        } else {
            None
        }
    })
    .into_group_map())
}

/// `lock_for_machine_cleanup` locks every interface currently owned by, or
/// attached to a DPU in, `machine_ids`, including BMC interfaces, in interface
/// ID order. Take the required segment and exploration locks first, then call
/// this before locking machine rows for cleanup.
pub async fn lock_for_machine_cleanup(
    txn: &mut PgConnection,
    machine_ids: &[MachineId],
) -> DatabaseResult<()> {
    let query = "SELECT id FROM machine_interfaces
        WHERE machine_id = ANY($1) OR attached_dpu_machine_id = ANY($1)
        ORDER BY id FOR UPDATE";
    sqlx::query(query)
        .bind(machine_ids)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// `find_by_machine_id_for_update` locks one machine's non-BMC interface rows in
/// ID order and returns their current snapshots.
///
/// Callers must acquire any network-segment advisory locks their transaction
/// needs before taking these row locks. The stable row order keeps concurrent
/// interface mutations from acquiring the same set of row locks in different
/// orders.
pub async fn find_by_machine_id_for_update(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> Result<Vec<MachineInterfaceSnapshot>, DatabaseError> {
    let query = r#"
        SELECT id
        FROM machine_interfaces
        WHERE machine_id = $1
          AND interface_type != 'Bmc'
        ORDER BY id
        FOR UPDATE
    "#;
    let interface_ids: Vec<MachineInterfaceId> = sqlx::query_scalar(query)
        .bind(machine_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if interface_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut interfaces = find_by(
        txn,
        ObjectColumnFilter::List(IdColumn, interface_ids.as_slice()),
    )
    .await?;
    interfaces.sort_by_key(|interface| interface.id);
    Ok(interfaces)
}

/// Counts the machine interfaces bound to a given segment.
///
/// Keep this predicate in sync with
/// [`crate::instance_address::segment_has_allocations`] (used by the
/// segment-drain reconcile).
pub async fn count_by_segment_id(
    conn: impl DbReader<'_>,
    segment_id: &NetworkSegmentId,
) -> Result<usize, DatabaseError> {
    let query = "SELECT count(*) FROM machine_interfaces WHERE segment_id = $1";
    let (address_count,): (i64,) = sqlx::query_as(query)
        .bind(segment_id)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(address_count.max(0) as usize)
}

pub async fn find_one(
    txn: impl DbReader<'_>,
    interface_id: MachineInterfaceId,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let mut interfaces = find_by(txn, ObjectColumnFilter::One(IdColumn, &interface_id)).await?;
    match interfaces.len() {
        0 => Err(DatabaseError::FindOneReturnedNoResultsError(
            interface_id.into(),
        )),
        1 => Ok(interfaces.remove(0)),
        _ => Err(DatabaseError::FindOneReturnedManyResultsError(
            interface_id.into(),
        )),
    }
}

/// Lock an interface for address selection and return its current segment.
///
/// Call inside a transaction, then read the current addresses before deciding
/// whether to insert or replace one. The parent row also serializes writers
/// when the requested address family has no row yet. Callers that allocate
/// from a pool must take the segment advisory lock before this row lock.
pub async fn lock_for_address_assignment(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> DatabaseResult<NetworkSegmentId> {
    let query = "SELECT segment_id FROM machine_interfaces WHERE id = $1 FOR UPDATE";
    sqlx::query_scalar(query)
        .bind(interface_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .ok_or(DatabaseError::FindOneReturnedNoResultsError(
            interface_id.into(),
        ))
}

/// Keep a host's BMC address stable while authorizing a saved hardware request.
/// The caller already holds the Machine lock. Forced cleanup takes interfaces first,
/// so fail without waiting on a busy row and let the controller retry its transaction.
pub async fn lock_bmc_interfaces(
    txn: &mut PgConnection,
    machine_id: carbide_uuid::machine::HostMachineId,
) -> DatabaseResult<()> {
    let query = "SELECT id FROM machine_interfaces WHERE machine_id = $1 AND interface_type = 'Bmc' ORDER BY id FOR UPDATE NOWAIT";
    sqlx::query(query)
        .bind(machine_id)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Optional metadata used while finding or creating a DHCP machine interface.
///
/// DHCPv4 and DHCPv6 for the same NIC intentionally converge on one
/// `machine_interfaces` row through the `(segment_id, mac_address)` invariant.
/// ExpectedInterface settings and the host-level primary declaration are
/// applied only while an existing row is unassociated. DHCP may still reconcile
/// its segment and addresses independently of those settings.
pub struct FindOrCreateMachineInterfaceOptions {
    /// ExpectedInterface declaration matched by the observed MAC address.
    pub expected_interface: Option<ExpectedInterface>,
    /// Host-level primary-interface declaration supplied by the caller.
    ///
    /// `Some(true)` selects this Host interface, `Some(false)` records that
    /// another Host interface was selected, and `None` leaves the
    /// role-specific or creation default unchanged.
    pub is_primary: Option<bool>,
    /// Time that an unused allocation remains eligible for reuse.
    pub retained_window: Option<chrono::Duration>,
}

pub async fn find_or_create_machine_interface(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
    mac_address: MacAddress,
    relays: &[IpAddr],
    expected_interface: Option<ExpectedInterface>,
    is_primary: Option<bool>,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    find_or_create_machine_interface_inner(
        txn,
        machine_id,
        mac_address,
        relays,
        FindOrCreateMachineInterfaceOptions {
            expected_interface,
            is_primary,
            retained_window,
        },
        None,
        None,
    )
    .await
}

/// Find or create a DHCP interface. A new interface restores a compatible
/// Preserved address or allocates the requested family.
/// Callers must lock `locked_segment_ids` before any interface writes;
/// a newly selected allocation segment outside that set
/// returns `FailedPrecondition` rather than acquiring another lock out of order.
pub async fn find_or_create_machine_interface_for_family(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
    mac_address: MacAddress,
    relays: &[IpAddr],
    options: FindOrCreateMachineInterfaceOptions,
    address_family: IpAddressFamily,
    locked_segment_ids: &[NetworkSegmentId],
) -> DatabaseResult<MachineInterfaceSnapshot> {
    find_or_create_machine_interface_inner(
        txn,
        machine_id,
        mac_address,
        relays,
        options,
        Some(address_family),
        Some(locked_segment_ids),
    )
    .await
}

async fn find_or_create_machine_interface_inner(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
    mac_address: MacAddress,
    relays: &[IpAddr],
    options: FindOrCreateMachineInterfaceOptions,
    address_family: Option<IpAddressFamily>,
    locked_segment_ids: Option<&[NetworkSegmentId]>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let FindOrCreateMachineInterfaceOptions {
        expected_interface,
        is_primary,
        retained_window,
    } = options;
    match machine_id {
        None => {
            tracing::info!(
                %mac_address,
                relays = ?relays,
                "No existing machine found",
            );
            let mut interface = validate_existing_mac_and_create_inner(
                &mut *txn,
                mac_address,
                relays,
                expected_interface,
                retained_window,
                address_family,
                locked_segment_ids,
            )
            .await?;
            apply_primary_declaration(&mut *txn, &mut interface, is_primary).await?;
            Ok(interface)
        }
        Some(_) => {
            let mut ifcs = find_by_mac_address(&mut *txn, mac_address).await?;
            match ifcs.len() {
                1 => Ok(ifcs.remove(0)),
                n => {
                    let relaystr = relays.iter().join(", ");
                    tracing::warn!(
                        %mac_address,
                        relay_ip_addresses = %relaystr,
                        matching_interface_count = n,
                        expected_interface_count = 1,
                        "Unexpected number of machine interfaces for MAC while machine is already known",
                    );
                    Err(DatabaseError::NetworkSegmentDuplicateMacAddress(
                        mac_address,
                    ))
                }
            }
        }
    }
}

/// Find or create a DHCP-seen interface without allocating any addresses.
///
/// This is used before family-specific DHCP allocation and by DHCPv6
/// information-request handling, where the packet proves interface presence but
/// must not consume a DHCP lease.
pub async fn find_or_create_observed_machine_interface(
    txn: &mut PgConnection,
    machine_id: Option<MachineId>,
    mac_address: MacAddress,
    relays: &[IpAddr],
    expected_interface: Option<ExpectedInterface>,
    is_primary: Option<bool>,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let expected_interface_type = expected_interface
        .as_ref()
        .map(|interface| interface.role.interface_type());
    let expected_primary_interface = expected_interface
        .as_ref()
        .and_then(|interface| interface.role.primary_interface_override());
    let interface_type = expected_interface_type.unwrap_or(InterfaceType::Data);
    match machine_id {
        None => {
            tracing::info!(
                %mac_address,
                relays = ?relays,
                "No existing machine found",
            );

            // Return an existing row when the MAC is already known on this segment.
            let mut interface_snapshot = find_by_mac_address(&mut *txn, mac_address).await?;
            let mut interface = match interface_snapshot.len() {
                0 => {
                    tracing::debug!(
                        %mac_address,
                        "No existing machine_interface with mac address exists yet, creating observed row",
                    );
                    let network_segments = network_segments_for_dhcp_relays(
                        &mut *txn,
                        relays,
                        expected_interface.as_ref(),
                    )
                    .await?;

                    if network_segments.is_empty() {
                        return Err(DatabaseError::FailedPrecondition(format!(
                            "No network segment defined for relay addresses: {:?}",
                            relays
                        )));
                    }

                    // Observed-only rows are specific to DHCPv6 INFORMATION-REQUEST.
                    // Use the already ordered first candidate; exact DHCPv6
                    // link-address matches are returned before prefix fallback candidates.
                    let segment = &network_segments[0];

                    // Only the selected segment may veto observed-row creation. With one
                    // relay, later candidates are fallback matches and must not block it.
                    if segment.config.allocation_strategy == AllocationStrategy::Reserved {
                        return Err(DatabaseError::internal(format!(
                            "segment {} configured for static DHCP leases only; no static reservation for MAC {mac_address}",
                            segment.config.name,
                        )));
                    }

                    create_without_addresses(
                        txn,
                        segment,
                        &mac_address,
                        expected_primary_interface.unwrap_or(true),
                        interface_type,
                        retained_window,
                    )
                    .await?
                }
                1 => {
                    tracing::debug!(
                        %mac_address,
                        "Mac address exists, validating the relay and returning it",
                    );
                    let mut existing_interface = interface_snapshot.remove(0);
                    reconcile_interface_segment(
                        txn,
                        &mut existing_interface,
                        relays,
                        expected_interface.as_ref(),
                        None,
                    )
                    .await?;
                    reconcile_unassociated_expected_interface_settings(
                        txn,
                        &mut existing_interface,
                        expected_interface_type,
                        expected_primary_interface,
                    )
                    .await?;
                    existing_interface
                }
                n => {
                    tracing::warn!(
                        %mac_address,
                        matching_interface_count = n,
                        expected_interface_count = 1,
                        "Unexpected number of existing machine interfaces for observed MAC",
                    );
                    return Err(DatabaseError::NetworkSegmentDuplicateMacAddress(
                        mac_address,
                    ));
                }
            };

            apply_primary_declaration(txn, &mut interface, is_primary).await?;
            Ok(interface)
        }
        Some(_) => {
            let mut ifcs = find_by_mac_address(&mut *txn, mac_address).await?;
            match ifcs.len() {
                1 => Ok(ifcs.remove(0)),
                n => {
                    let relaystr = relays.iter().join(", ");
                    tracing::warn!(
                        %mac_address,
                        relay_ip_addresses = %relaystr,
                        matching_interface_count = n,
                        expected_interface_count = 1,
                        "Unexpected number of machine interfaces for MAC while machine is already known",
                    );
                    Err(DatabaseError::NetworkSegmentDuplicateMacAddress(
                        mac_address,
                    ))
                }
            }
        }
    }
}

/// Update ExpectedInterface settings only while the interface remains
/// unassociated.
///
/// The ownership predicate is part of the database update so an association
/// racing with ExpectedMachine reconciliation cannot be overwritten by stale
/// snapshot data. Returns `true` only when at least one setting changed;
/// already-matching or associated rows return `false`.
pub async fn update_unassociated_expected_interface_settings(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    interface_type: Option<InterfaceType>,
    primary_interface: Option<bool>,
) -> DatabaseResult<bool> {
    if interface_type.is_none() && primary_interface.is_none() {
        return Ok(false);
    }

    let query = r#"
UPDATE machine_interfaces
SET interface_type = COALESCE($1::interface_type, interface_type),
    primary_interface = COALESCE($2::boolean, primary_interface)
WHERE id = $3::uuid
  AND association_type = 'None'::association_type
  AND machine_id IS NULL
  AND attached_dpu_machine_id IS NULL
  AND switch_id IS NULL
  AND power_shelf_id IS NULL
  AND (
      ($1::interface_type IS NOT NULL AND interface_type IS DISTINCT FROM $1::interface_type)
      OR ($2::boolean IS NOT NULL AND primary_interface IS DISTINCT FROM $2::boolean)
  )
"#;
    let changed = sqlx::query(query)
        .bind(interface_type)
        .bind(primary_interface)
        .bind(interface_id)
        .execute(&mut *txn)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(|error| DatabaseError::query(query, error))?;
    if changed {
        // Only primary and BMC interfaces publish DNS names, so this changes
        // what the zone serves.
        crate::dns::domain::bump_serial_for_interface(txn, interface_id).await?;
    }
    Ok(changed)
}

/// Reconcile role-derived ExpectedInterface settings on an unassociated row.
///
/// ExpectedMachine is an ingestion template. Once a machine, DPU, switch, or
/// power shelf owns the row, its interface type and primary-interface setting
/// belong to managed state and are left unchanged.
async fn reconcile_unassociated_expected_interface_settings(
    txn: &mut PgConnection,
    interface: &mut MachineInterfaceSnapshot,
    interface_type: Option<InterfaceType>,
    primary_interface: Option<bool>,
) -> DatabaseResult<()> {
    if !interface_is_unassociated(interface) {
        return Ok(());
    }

    let interface_type =
        interface_type.filter(|interface_type| interface.interface_type != *interface_type);
    let primary_interface =
        primary_interface.filter(|primary| interface.primary_interface != *primary);
    if interface_type.is_none() && primary_interface.is_none() {
        return Ok(());
    }

    if update_unassociated_expected_interface_settings(
        txn,
        interface.id,
        interface_type,
        primary_interface,
    )
    .await?
    {
        if let Some(interface_type) = interface_type {
            interface.interface_type = interface_type;
        }
        if let Some(primary_interface) = primary_interface {
            interface.primary_interface = primary_interface;
        }
    } else {
        // Another transaction may have associated or already reconciled the
        // row after this snapshot was read. Return current state to the DHCP
        // caller instead of leaking the stale ownership fields.
        *interface = find_one(&mut *txn, interface.id).await?;
    }
    Ok(())
}

/// Return whether no machine, DPU, switch, or power shelf owns an interface.
///
/// `association_type` is checked together with every ownership column because
/// this predicate protects ExpectedMachine reconciliation from changing
/// already-managed interface settings.
fn interface_is_unassociated(interface: &MachineInterfaceSnapshot) -> bool {
    matches!(
        interface.association_type,
        Some(InterfaceAssociationType::None)
    ) && interface.machine_id.is_none()
        && interface.attached_dpu_machine_id.is_none()
        && interface.switch_id.is_none()
        && interface.power_shelf_id.is_none()
}

/// Apply the host-level primary declaration to an unassociated interface row.
///
/// Role-specific defaults are established before this function runs. The
/// caller may override that value for a Host interface, but ExpectedMachine
/// must not alter primary-interface state after another resource owns the row.
async fn apply_primary_declaration(
    txn: &mut PgConnection,
    interface: &mut MachineInterfaceSnapshot,
    is_primary: Option<bool>,
) -> DatabaseResult<()> {
    if !interface_is_unassociated(interface) {
        return Ok(());
    }

    // The primary-interface uniqueness index is machine-scoped. The ownership
    // guard keeps this declaration from changing an attached DPU, switch, or
    // power-shelf interface that also has no machine_id.
    let Some(is_primary) = is_primary.filter(|primary| interface.primary_interface != *primary)
    else {
        return Ok(());
    };
    if update_unassociated_expected_interface_settings(txn, interface.id, None, Some(is_primary))
        .await?
    {
        interface.primary_interface = is_primary;
    } else {
        *interface = find_one(&mut *txn, interface.id).await?;
    }
    Ok(())
}

/// Resolve DHCP candidate network segments for a relay list and optional
/// expected-interface declaration.
pub async fn network_segments_for_dhcp_relays(
    conn: impl DbReader<'_>,
    relays: &[IpAddr],
    expected_interface: Option<&ExpectedInterface>,
) -> DatabaseResult<Vec<NetworkSegment>> {
    let segments = db_network_segment::for_relay_all(conn, relays).await?;
    select_dhcp_relay_segments(segments, relays, expected_interface)
}

/// Apply first-allocation rules to relay candidates, including the exact
/// DHCPv6 link and the declared segment type, without a second lookup.
fn select_dhcp_relay_segments(
    mut segments: Vec<NetworkSegment>,
    relays: &[IpAddr],
    expected_interface: Option<&ExpectedInterface>,
) -> DatabaseResult<Vec<NetworkSegment>> {
    let selected_network_segment_type =
        expected_interface.and_then(ExpectedInterface::resolved_network_segment_type);
    let guarded_network_segment_type =
        expected_interface.and_then(ExpectedInterface::segment_type_guard);
    let exact_ids = exact_dhcpv6_link_address_segment_ids(&segments, relays);
    let (filter, protocol) = if exact_ids.is_empty() {
        (selected_network_segment_type, "DHCP")
    } else {
        // An exact DHCPv6 link-address is authoritative. A typed guard still
        // applies, but a legacy segment hint cannot override that exact match.
        segments.retain(|segment| exact_ids.contains(&segment.id));
        (guarded_network_segment_type, "DHCPv6")
    };
    if let Some(segment_type) = filter {
        if guarded_network_segment_type.is_some()
            && !segments
                .iter()
                .any(|segment| segment.config.segment_type == segment_type)
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "{protocol} relay addresses {} do not identify the expected {segment_type} network segment type; candidates: [{}]",
                relays.iter().join(", "),
                describe_segment_candidates(&segments),
            )));
        }
        segments.retain(|segment| segment.config.segment_type == segment_type);
    }
    Ok(segments)
}

fn describe_segment_candidates(segments: &[NetworkSegment]) -> String {
    segments
        .iter()
        .map(|segment| format!("{} ({})", segment.id, segment.config.segment_type))
        .join(", ")
}

/// Returns relay candidate IDs that exactly match a DHCPv6 link-address.
///
/// `network_prefixes.dhcpv6_link_address` is unique at the DB layer, so a
/// single relay/link-address can produce at most one exact segment. Multiple
/// IDs here mean the caller supplied multiple distinct relay inputs.
fn exact_dhcpv6_link_address_segment_ids(
    network_segments: &[NetworkSegment],
    relays: &[IpAddr],
) -> Vec<NetworkSegmentId> {
    network_segments
        .iter()
        .filter(|segment| {
            segment.prefixes.iter().any(|prefix| {
                prefix
                    .dhcpv6_link_address
                    .is_some_and(|link_address| relays.contains(&link_address))
            })
        })
        .map(|segment| segment.id)
        .collect()
}

/// Do basic validating on existing MACs and create the interface if it does not exist.
pub async fn validate_existing_mac_and_create(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    relays: &[IpAddr],
    expected_interface: Option<ExpectedInterface>,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    validate_existing_mac_and_create_inner(
        txn,
        mac_address,
        relays,
        expected_interface,
        retained_window,
        None,
        None,
    )
    .await
}

/// When a family is requested, only that family is allocated. An existing
/// stateful address keeps its policy; a missing family uses the current
/// declaration. Segment guards still apply when checking an existing link.
async fn validate_existing_mac_and_create_inner(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    relays: &[IpAddr],
    expected_interface: Option<ExpectedInterface>,
    retained_window: Option<chrono::Duration>,
    address_family: Option<IpAddressFamily>,
    locked_segment_ids: Option<&[NetworkSegmentId]>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let expected_interface_type = expected_interface
        .as_ref()
        .map(|interface| interface.role.interface_type());
    let expected_primary_interface = expected_interface
        .as_ref()
        .and_then(|interface| interface.role.primary_interface_override());
    let interface_type = expected_interface_type.unwrap_or(InterfaceType::Data);
    let mut interface_snapshot = find_by_mac_address(&mut *txn, mac_address).await?;
    match &interface_snapshot.len() {
        0 => {
            tracing::debug!(
                %mac_address,
                "No existing machine_interface with mac address exists yet, creating one",
            );

            let policy = expected_interface
                .as_ref()
                .and_then(|interface| interface.ip_allocation);
            let mut network_segments = match network_segments_for_dhcp_relays(
                &mut *txn,
                relays,
                expected_interface.as_ref(),
            )
            .await
            {
                Ok(segments) => segments,
                Err(error) => {
                    return Err(initial_dhcp_selection_error(
                        &mut *txn,
                        error,
                        mac_address,
                        address_family,
                        policy,
                    )
                    .await);
                }
            };
            let reservation =
                dhcp_reservation(txn, mac_address, address_family, policy, &network_segments)
                    .await?;
            reservation.validate_segments(mac_address, &network_segments)?;
            network_segments.retain(|segment| match reservation {
                DhcpReservation::Learn(_) => {
                    segment
                        .config
                        .segment_type
                        .uses_machine_interface_addresses()
                        && !segment.is_marked_as_deleted()
                }
                DhcpReservation::Restore(_) => segment
                    .config
                    .segment_type
                    .uses_machine_interface_addresses(),
                DhcpReservation::Release(_) => {
                    !segment
                        .config
                        .segment_type
                        .uses_machine_interface_addresses()
                        || !segment.is_marked_as_deleted()
                }
                DhcpReservation::Unchanged => true,
            });
            if let DhcpReservation::Restore(address) = reservation {
                if network_segments.is_empty() {
                    return Err(DatabaseError::FailedPrecondition(format!(
                        "cannot restore parked address {address} for MAC {mac_address}: no network segment selected by relay addresses {relays:?}"
                    )));
                }
                let segment = locked_restore_segment(
                    address,
                    &network_segments,
                    locked_segment_ids.unwrap_or_default(),
                )
                .map_err(|error| parked_selection_error(error, Some(address), mac_address))?;
                let id = insert_named_interface(
                    txn,
                    segment,
                    &mac_address,
                    expected_primary_interface.unwrap_or(true),
                    &[address],
                    interface_type,
                )
                .await?;
                restore_parked_address(txn, id, mac_address, address).await?;
                let snapshot = find_one(&mut *txn, id).await?;
                return restore_retained_boot_interface(txn, snapshot, retained_window).await;
            }

            if !network_segments.is_empty() {
                for segment in &network_segments {
                    validate_dynamic_allocation(segment, mac_address)?;
                }

                if let Some(address_family) = address_family {
                    let candidate_segment_ids =
                        network_segments.iter().map(|segment| segment.id).join(", ");

                    // Reuse the existing dynamic create path unchanged: each
                    // candidate snapshot now exposes only the requested family,
                    // so its normal retry and lock strategy stays correct.
                    network_segments.retain_mut(|segment| {
                        segment
                            .prefixes
                            .retain(|prefix| prefix.prefix.is_address_family(address_family));
                        !segment.prefixes.is_empty()
                    });

                    if network_segments.is_empty() {
                        let family_label = match address_family {
                            IpAddressFamily::Ipv4 => "IPv4",
                            IpAddressFamily::Ipv6 => "IPv6",
                        };
                        return Err(DatabaseError::FailedPrecondition(format!(
                            "DHCP request received for candidate network segments {candidate_segment_ids} without an {family_label} prefix",
                        )));
                    }
                }

                if let Some(locked_segment_ids) = locked_segment_ids
                    && let Some(segment) = network_segments
                        .iter()
                        .find(|segment| !locked_segment_ids.contains(&segment.id))
                {
                    return Err(DatabaseError::FailedPrecondition(format!(
                        "network segment {} was not locked before DHCP interface reconciliation",
                        segment.id,
                    )));
                }
                let allocation_type = initial_dhcp_allocation_type(expected_interface.as_ref());
                let interface = create_dynamic(
                    txn,
                    &network_segments,
                    &mac_address,
                    expected_primary_interface.unwrap_or(true),
                    interface_type,
                    allocation_type,
                    match reservation {
                        DhcpReservation::Release(address) => Some(address),
                        _ => None,
                    },
                )
                .await?;
                if let DhcpReservation::Learn(family) = reservation {
                    mark_learned_address(txn, interface.id, family).await?;
                }
                restore_retained_boot_interface(txn, interface, retained_window).await
            } else {
                Err(DatabaseError::FailedPrecondition(format!(
                    "No network segment defined for relay addresses: {:?}",
                    relays
                )))
            }
        }
        1 => {
            tracing::debug!(
                %mac_address,
                "Mac address exists, validating the relay and returning it",
            );

            // TODO(chet): I don't like that it's mut here, but this seems to be
            // a pattern in this module in general, especially since we may or may
            // not update the interface. Consider having reconcile_interface_segment
            // just return the interface, which would probably look a lot better.
            let mut existing_interface = interface_snapshot.remove(0);
            let locked_initial_allocation = if let Some(family) = address_family
                && !matches!(
                    crate::machine_interface_address::find_allocation_type_for_family(
                        &mut *txn,
                        existing_interface.id,
                        family
                    )
                    .await?,
                    Some(AllocationType::Dhcp | AllocationType::Static)
                ) {
                let current_segment_id =
                    lock_for_address_assignment(txn, existing_interface.id).await?;
                if let Some(locked_segment_ids) = locked_segment_ids
                    && !locked_segment_ids.contains(&current_segment_id)
                {
                    return Err(DatabaseError::FailedPrecondition(format!(
                        "network segment {current_segment_id} was not locked before DHCP interface reconciliation",
                    )));
                }
                existing_interface = find_one(&mut *txn, existing_interface.id).await?;
                locked_segment_ids.map(|ids| (family, ids))
            } else {
                None
            };
            let apply_expected_allocation = match address_family {
                Some(family) => {
                    can_apply_expected_allocation(&mut *txn, existing_interface.id, family).await?
                }
                None => true,
            };
            let expected_allocation = expected_interface
                .as_ref()
                .filter(|_| apply_expected_allocation);
            if let Err(error) = reconcile_interface_segment(
                txn,
                &mut existing_interface,
                relays,
                expected_allocation,
                locked_initial_allocation,
            )
            .await
            {
                return Err(initial_dhcp_selection_error(
                    &mut *txn,
                    error,
                    mac_address,
                    address_family,
                    expected_allocation.and_then(|interface| interface.ip_allocation),
                )
                .await);
            }
            reconcile_unassociated_expected_interface_settings(
                txn,
                &mut existing_interface,
                expected_interface_type,
                expected_primary_interface,
            )
            .await?;
            Ok(existing_interface)
        }
        n => {
            tracing::warn!(
                %mac_address,
                matching_interface_count = n,
                expected_interface_count = 1,
                "Unexpected number of existing machine interfaces for MAC during DHCP validation",
            );
            Err(DatabaseError::NetworkSegmentDuplicateMacAddress(
                mac_address,
            ))
        }
    }
}

#[derive(Clone, Copy)]
enum DhcpReservation {
    Unchanged,
    Learn(IpAddressFamily),
    Restore(IpAddr),
    Release(IpAddr),
}

impl DhcpReservation {
    fn to_restore(self) -> Option<IpAddr> {
        match self {
            Self::Restore(address) => Some(address),
            _ => None,
        }
    }

    fn validate_segments(self, mac: MacAddress, segments: &[NetworkSegment]) -> DatabaseResult<()> {
        match self {
            Self::Learn(_) | Self::Restore(_) => {
                validate_preserved_segment_candidates(mac, self.to_restore(), segments)
            }
            Self::Release(address) => validate_park_replacement_destination(mac, address, segments),
            Self::Unchanged => Ok(()),
        }
    }
}

/// Only an explicit policy may change a parked reservation. Fixed handles
/// replacement in the preallocator, for the fixed address's family.
async fn dhcp_reservation(
    txn: &mut PgConnection,
    mac: MacAddress,
    family: Option<IpAddressFamily>,
    policy: Option<ExpectedInterfaceIpAllocation>,
    candidates: &[NetworkSegment],
) -> DatabaseResult<DhcpReservation> {
    use ExpectedInterfaceIpAllocation::{Dynamic, Preserved, Retained};

    match (policy, family) {
        (Some(Preserved), None) => Err(DatabaseError::InvalidArgument(format!(
            "preserved allocation for MAC {mac} requires a stateful DHCP address family"
        ))),
        (Some(Preserved), Some(family)) => Ok(machine_interface_address::lock_parked_address(
            txn, mac, family,
        )
        .await?
        .map_or(DhcpReservation::Learn(family), DhcpReservation::Restore)),
        (Some(Dynamic | Retained), Some(family))
            if candidates.iter().any(|segment| {
                segment
                    .config
                    .segment_type
                    .uses_machine_interface_addresses()
            }) =>
        {
            Ok(
                machine_interface_address::lock_parked_address(txn, mac, family)
                    .await?
                    .map_or(DhcpReservation::Unchanged, DhcpReservation::Release),
            )
        }
        _ => Ok(DhcpReservation::Unchanged),
    }
}

fn validate_park_replacement_destination(
    mac: MacAddress,
    parked: IpAddr,
    segments: &[NetworkSegment],
) -> DatabaseResult<()> {
    if !segments.is_empty()
        && segments.iter().all(|segment| {
            segment
                .config
                .segment_type
                .uses_machine_interface_addresses()
                && segment.is_marked_as_deleted()
        })
    {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot replace parked address {parked} for MAC {mac}: selected network segments [{}] are being deleted",
            describe_segment_candidates(segments)
        )));
    }
    Ok(())
}

fn initial_dhcp_allocation_type(expected: Option<&ExpectedInterface>) -> AllocationType {
    match expected.map(ExpectedInterface::resolved_ip_allocation) {
        Some(
            ExpectedInterfaceIpAllocation::Retained | ExpectedInterfaceIpAllocation::Preserved,
        ) => AllocationType::Static,
        _ => AllocationType::Dhcp,
    }
}

fn parked_selection_error(
    error: DatabaseError,
    parked: Option<IpAddr>,
    mac: MacAddress,
) -> DatabaseError {
    match (parked, error) {
        (Some(address), DatabaseError::FailedPrecondition(reason)) => {
            DatabaseError::FailedPrecondition(format!(
                "cannot restore parked address {address} for MAC {mac}: {reason}"
            ))
        }
        (_, error) => error,
    }
}

/// A rejected DHCP request cannot reattach a park. Read it only to explain
/// a segment mismatch; a failed SQL transaction cannot service another query.
async fn initial_dhcp_selection_error(
    conn: impl DbReader<'_>,
    error: DatabaseError,
    mac: MacAddress,
    family: Option<IpAddressFamily>,
    policy: Option<ExpectedInterfaceIpAllocation>,
) -> DatabaseError {
    if let Some(family) = family
        && policy == Some(ExpectedInterfaceIpAllocation::Preserved)
        && matches!(error, DatabaseError::FailedPrecondition(_))
    {
        match machine_interface_address::find_reserved(conn, Some(mac), None).await {
            Ok(rows) => {
                let parked = rows
                    .into_iter()
                    .map(|row| row.address)
                    .find(|ip| ip.address_family() == family);
                return parked_selection_error(error, parked, mac);
            }
            Err(lookup_error) => {
                tracing::warn!(%mac, %lookup_error, "Could not look up parked address for DHCP selection error")
            }
        }
    }
    error
}

/// Read the reservation for an early DHCP selection error without taking an
/// allocation lock. An initialized family is not trying to restore a park.
pub async fn parked_address_for_initial_dhcp<DB>(
    txn: &mut DB,
    mac: MacAddress,
    family: IpAddressFamily,
) -> DatabaseResult<Option<IpAddr>>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let Some(parked) = machine_interface_address::find_reserved(&mut *txn, Some(mac), None)
        .await?
        .into_iter()
        .map(|row| row.address)
        .find(|address| address.is_address_family(family))
    else {
        return Ok(None);
    };
    for interface in find_by_mac_address(&mut *txn, mac).await? {
        if !can_apply_expected_allocation(&mut *txn, interface.id, family).await? {
            return Ok(None);
        }
    }
    Ok(Some(parked))
}

/// Check after relay and explicit segment selection, so an exact DHCPv6 link
/// to a Tenant network cannot fall back to a different infrastructure prefix.
fn validate_preserved_segment_candidates(
    mac: MacAddress,
    parked: Option<IpAddr>,
    segments: &[NetworkSegment],
) -> DatabaseResult<()> {
    if segments.is_empty() {
        return Ok(());
    }
    let mut physical = segments
        .iter()
        .filter(|segment| {
            segment
                .config
                .segment_type
                .uses_machine_interface_addresses()
        })
        .peekable();
    if physical.peek().is_none() {
        let error = DatabaseError::FailedPrecondition(format!(
            "preserved allocation for MAC {mac} cannot use a tenant network segment; selected segments: [{}]",
            describe_segment_candidates(segments),
        ));
        return Err(parked_selection_error(error, parked, mac));
    }
    if parked.is_none() && physical.all(NetworkSegment::is_marked_as_deleted) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot learn a preserved address for MAC {mac}: selected network segments [{}] are being deleted",
            describe_segment_candidates(segments)
        )));
    }
    Ok(())
}

/// DHCP reads these segment snapshots after taking the allocator locks. Normal
/// deletion takes the same lock exclusively before checking for active owners.
fn segment_for_parked_address(
    address: IpAddr,
    segments: &[NetworkSegment],
) -> DatabaseResult<&NetworkSegment> {
    for segment in segments.iter().filter(|segment| {
        segment
            .config
            .segment_type
            .uses_machine_interface_addresses()
    }) {
        if let Some(prefix) = segment
            .prefixes
            .iter()
            .find(|prefix| prefix.prefix.contains(address))
        {
            if segment.is_marked_as_deleted() {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "selected network segment {} is being deleted",
                    segment.id,
                )));
            }
            // A learned address can outlive a prefix reconfiguration. The dynamic
            // pool may shrink around a Static reservation, but the gateway and
            // SVI belong to the network itself.
            if let Some(reason) = reserved_host_address_reason(prefix, address) {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "it is {reason} on prefix {} of selected network segment {}",
                    prefix.prefix, segment.id,
                )));
            }
            return Ok(segment);
        }
    }
    Err(DatabaseError::FailedPrecondition(format!(
        "no compatible prefix on selected network segments [{}]",
        describe_segment_candidates(segments),
    )))
}

/// Choose a restore destination from the relay candidates locked before the
/// interface. A newly visible segment cannot be admitted mid-transaction.
fn locked_restore_segment<'a>(
    address: IpAddr,
    candidates: &'a [NetworkSegment],
    locked_segment_ids: &[NetworkSegmentId],
) -> DatabaseResult<&'a NetworkSegment> {
    let segment = segment_for_parked_address(address, candidates)?;
    if !locked_segment_ids.contains(&segment.id) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "network segment {} was not locked before the restore",
            segment.id,
        )));
    }
    Ok(segment)
}

/// Point-to-point links and host routes have no reserved subnet endpoints.
fn reserved_host_address_reason(prefix: &NetworkPrefix, address: IpAddr) -> Option<&'static str> {
    if prefix.gateway == Some(address) || prefix.svi_ip == Some(address) {
        return Some("a gateway or SVI");
    }
    match (prefix.prefix, address) {
        (IpNetwork::V4(network), IpAddr::V4(ip))
            if network.prefix() < 31 && (ip == network.network() || ip == network.broadcast()) =>
        {
            Some("the network or broadcast address")
        }
        (IpNetwork::V6(network), IpAddr::V6(ip))
            if network.prefix() < 127 && ip == network.network() =>
        {
            Some("the subnet-router anycast address")
        }
        _ => None,
    }
}

async fn restore_parked_address(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    mac: MacAddress,
    address: IpAddr,
) -> DatabaseResult<()> {
    if machine_interface_address::restore_reserved(txn, interface_id, mac, address.address_family())
        .await?
        != Some(address)
    {
        return Err(DatabaseError::internal(format!(
            "parked address {address} for MAC {mac} was not restored to interface {interface_id}"
        )));
    }
    Ok(())
}

async fn mark_learned_address(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    family: IpAddressFamily,
) -> DatabaseResult<()> {
    if !machine_interface_address::mark_reserved(txn, interface_id, family).await? {
        return Err(DatabaseError::internal(format!(
            "no learned {family:?} address to preserve for interface {interface_id}"
        )));
    }
    Ok(())
}

/// Restore a compatible parked address or assign the missing family under
/// the caller's segment and interface locks. A successful explicit assignment
/// may supersede that family's parked address; omission never releases it.
/// Read `segment` after locking it so restoration can see a pending deletion.
/// Restoration precedes the dynamic-only checks: a parked address is an existing
/// reservation, not a request for a new address from the pool.
pub async fn assign_missing_dhcp_family(
    txn: &mut PgConnection,
    interface: &MachineInterfaceSnapshot,
    segment: &NetworkSegment,
    family: IpAddressFamily,
    expected: Option<&ExpectedInterface>,
) -> DatabaseResult<()> {
    let mac = interface.mac_address;
    let policy = expected.and_then(|interface| interface.ip_allocation);
    if policy == Some(ExpectedInterfaceIpAllocation::Preserved)
        && segment.config.segment_type == NetworkSegmentType::Admin
    {
        // DHCP already locked this interface. Discovery may have attached it
        // to a DPU since DHCP first read the interface snapshot.
        const QUERY: &str = concatcp!(
            "SELECT EXISTS (SELECT 1 FROM machine_interfaces mi WHERE mi.id = $1 AND ",
            DPU_SERVED_HOST_LINK,
            ")"
        );
        let dpu_served: bool = sqlx::query_scalar(QUERY)
            .bind(interface.id)
            .fetch_one(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(QUERY, error))?;
        if dpu_served {
            return Err(preserved_on_dpu_host_link(mac));
        }
    }
    // With no prefix there will be no new lease. Do not release a parked
    // reservation for a replacement that cannot be assigned.
    let has_prefix = segment
        .prefixes
        .iter()
        .any(|prefix| prefix.prefix.is_address_family(family));
    let reservation = dhcp_reservation(
        txn,
        mac,
        (has_prefix || policy == Some(ExpectedInterfaceIpAllocation::Preserved)).then_some(family),
        policy,
        std::slice::from_ref(segment),
    )
    .await?;
    reservation.validate_segments(mac, std::slice::from_ref(segment))?;
    // A restored address is already reserved. Fresh pool allocations still
    // report a static-only segment before checking the declaration's guard.
    if reservation.to_restore().is_none() {
        validate_dynamic_allocation(segment, mac)?;
    }
    if let Some(guard) = expected.and_then(ExpectedInterface::segment_type_guard)
        && segment.config.segment_type != guard
    {
        let reason = format!(
            "expected interface {mac} must allocate on a {guard} segment, not {} (segment {})",
            segment.config.segment_type, segment.id,
        );
        return Err(parked_selection_error(
            DatabaseError::FailedPrecondition(reason),
            reservation.to_restore(),
            mac,
        ));
    }
    if let DhcpReservation::Restore(address) = reservation {
        segment_for_parked_address(address, std::slice::from_ref(segment))
            .map_err(|error| parked_selection_error(error, Some(address), mac))?;
        restore_parked_address(txn, interface.id, mac, address).await?;
        sync_hostname_after_address_assignment(txn, interface.id, segment.config.subdomain_id)
            .await?;
    } else {
        if let DhcpReservation::Release(address) = reservation {
            machine_interface_address::release_reserved(txn, Some(mac), Some(address)).await?;
        }
        let addresses = allocate_address_for_family(
            txn,
            interface.id,
            segment,
            family,
            initial_dhcp_allocation_type(expected),
        )
        .await?;
        if matches!(reservation, DhcpReservation::Learn(_)) {
            if addresses.is_empty() {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "no {family:?} prefix on selected network segment {} for MAC {mac}",
                    segment.id
                )));
            }
            mark_learned_address(txn, interface.id, family).await?;
        }
    }
    Ok(())
}

/// Reject fresh pool allocation on a Reserved segment, where the MAC needs a static reservation.
fn validate_dynamic_allocation(
    segment: &NetworkSegment,
    mac_address: MacAddress,
) -> DatabaseResult<()> {
    if segment.config.allocation_strategy == AllocationStrategy::Reserved {
        return Err(DatabaseError::internal(format!(
            "segment {} configured for static DHCP leases only; no static reservation for MAC {mac_address}",
            segment.config.name,
        )));
    }
    Ok(())
}

/// Ensure a a `machine_interface` exists for the `mac_address` with its
/// reserved allocation, either falling into a Carbide-managed segment (when
/// there is a match within a managed prefix), or into the `static_assignments`
/// segment for IPs that are outside of managed networks.
///
/// Calls are idempotent on the input `(mac_address, static_ip)`, meaning
/// repeat calls return `Ok(())` if/once the end state matches the request.
///
/// Errors on conflicts that need operator attention, e.g.
/// - The interface for this MAC exists but carries different addresses, or,
/// - The IP is already allocated to a different MAC.
///
/// Called as part of site-explorer iterations (when an ExpectedMachine has a
/// static assignment/reservation configured), and from the DHCP `discover()`
/// path (when a client whose configuration expects a static address) to ensure
/// the fixed-address is returned.
pub async fn preallocate_machine_interface(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    static_ip: IpAddr,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<()> {
    preallocate_machine_interface_with_options(
        txn,
        mac_address,
        static_ip,
        PreallocationOptions {
            interface_type: InterfaceType::Data,
            primary_interface: None,
            segment_type_guard: None,
            require_managed_prefix: false,
            from_expected_machine: false,
            explicit_fixed_policy: false,
        },
        retained_window,
    )
    .await
}

pub async fn preallocate_bmc_machine_interface(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    static_ip: IpAddr,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<()> {
    preallocate_machine_interface_with_options(
        txn,
        mac_address,
        static_ip,
        PreallocationOptions {
            interface_type: InterfaceType::Bmc,
            primary_interface: Some(false),
            segment_type_guard: None,
            require_managed_prefix: false,
            from_expected_machine: false,
            explicit_fixed_policy: false,
        },
        retained_window,
    )
    .await
}

/// Create or reconcile a fixed ExpectedInterface reservation.
///
/// The fixed address is applied only before this family's first stateful
/// allocation. Role-derived interface settings apply to a new or unassociated
/// row, but ExpectedMachine does not reclassify an already-associated interface.
/// Only an explicitly declared Fixed policy may release the MAC's parked
/// address in that family. If assignment fails, roll back the transaction
/// so the parked address remains reserved.
pub async fn preallocate_expected_machine_interface(
    txn: &mut PgConnection,
    expected_interface: &ExpectedInterface,
    explicit_fixed_policy: bool,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<()> {
    let mac_address = expected_interface
        .require_mac_address()
        .map_err(|message| DatabaseError::InvalidArgument(message.to_string()))?;
    let static_ip = expected_interface
        .fixed_reservation_ip()
        .map_err(|message| {
            DatabaseError::InvalidArgument(format!(
                "expected interface {}: {message}",
                expected_interface.identity(),
            ))
        })?;

    preallocate_machine_interface_with_options(
        txn,
        mac_address,
        static_ip,
        PreallocationOptions {
            interface_type: expected_interface.role.interface_type(),
            primary_interface: expected_interface.role.primary_interface_override(),
            segment_type_guard: expected_interface.segment_type_guard(),
            require_managed_prefix: !expected_interface.allows_static_assignments_fallback(),
            from_expected_machine: true,
            explicit_fixed_policy,
        },
        retained_window,
    )
    .await
}

/// Settings used to create or reconcile a fixed-address reservation.
///
/// ExpectedMachine limits address reconciliation to first allocation, separate
/// from whether the caller can change an associated row's role and primary flag.
#[derive(Clone, Copy)]
struct PreallocationOptions {
    /// Interface type used for new rows and eligible existing rows.
    interface_type: InterfaceType,
    /// Explicit primary-interface value, or `None` to keep the existing/default
    /// value.
    primary_interface: Option<bool>,
    /// Segment type that the fixed address must resolve to.
    segment_type_guard: Option<NetworkSegmentType>,
    /// Require a managed prefix to contain the fixed address instead of
    /// falling back to `static-assignments`.
    require_managed_prefix: bool,
    /// Restrict addresses to first allocation and metadata to unassociated rows.
    from_expected_machine: bool,
    /// Inferred Fixed and generic preallocation never supersede a parked reservation.
    explicit_fixed_policy: bool,
}

/// Only an explicit Fixed assignment may release this MAC's parked family.
/// Check the replacement is a host address after fencing physical SVI
/// allocation, before removing the old ownership.
pub async fn release_parked_for_fixed_address(
    txn: &mut PgConnection,
    mac: MacAddress,
    address: IpAddr,
    segment: &NetworkSegment,
) -> DatabaseResult<()> {
    if segment.config.name == db_network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME
        || !segment
            .config
            .segment_type
            .uses_machine_interface_addresses()
    {
        return Ok(());
    }
    let segment_id = segment.id;
    let family = address.address_family();
    let Some(parked) = machine_interface_address::lock_parked_address(txn, mac, family).await?
    else {
        return Ok(());
    };
    // Inventory batch updates can already hold interface locks. Never wait
    // here for an allocator that may need one of those rows.
    if !try_lock_network_segment_exclusive(txn, segment_id).await? {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot replace parked address {parked} for MAC {mac}: network segment {segment_id} is in use; retry the fixed assignment"
        )));
    }
    let destination = db_network_segment::for_static_address(&mut *txn, address).await?;
    if destination.id != segment_id {
        return Err(DatabaseError::FailedPrecondition(format!(
            "cannot replace parked address {parked} for MAC {mac}: fixed address {address} now belongs to network segment {}, not {segment_id}",
            destination.id
        )));
    }
    validate_park_replacement_destination(mac, parked, std::slice::from_ref(&destination))?;
    for prefix in &destination.prefixes {
        if let Some(reason) = reserved_host_address_reason(prefix, address) {
            return Err(DatabaseError::FailedPrecondition(format!(
                "cannot replace parked address {parked} for MAC {mac}: fixed address {address} is {reason} on prefix {} of network segment {segment_id}",
                prefix.prefix,
            )));
        }
    }
    machine_interface_address::release_reserved(txn, Some(mac), Some(parked)).await?;
    Ok(())
}

/// If a machine interface row already exists for `mac_address`, reconcile it
/// against the requested static IP and interface settings:
///   - Returns `Ok(true)` when an existing row can use `static_ip`. Updates
///     its interface settings when allowed. ExpectedMachine leaves initialized
///     families unchanged; generic reservations may replace DHCP/SLAAC rows.
///   - Returns `Ok(false)` when no row exists for `mac_address` -- caller should create.
///   - Generic reservations reject a different existing `Static` address.
///     Every exact static reservation must agree with a resolved target segment.
async fn reconcile_existing_preallocation(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    static_ip: IpAddr,
    options: PreallocationOptions,
    known_target_segment: Option<&NetworkSegment>,
) -> DatabaseResult<bool> {
    let existing = find_by_mac_address(&mut *txn, mac_address).await?;
    let Some(mut iface) = existing.into_iter().next() else {
        return Ok(false);
    };
    // ExpectedMachine allocation takes its segment locks below before locking
    // the interface. Generic fixed assignments need only the interface lock.
    if !options.from_expected_machine {
        lock_for_address_assignment(&mut *txn, iface.id).await?;
        iface = find_one(&mut *txn, iface.id).await?;
    }

    if options.from_expected_machine {
        if let Some(target_segment) = known_target_segment
            && iface.segment_id != target_segment.id
            && let Some(address) =
                crate::machine_interface_address::find_by_address(&mut *txn, static_ip).await?
            && address.id == iface.id
            && address.allocation_type == AllocationType::Static
            && address.segment_id != target_segment.id
        {
            return Err(DatabaseError::InvalidArgument(format!(
                "a machine interface already exists for MAC {mac_address} on segment {}; fixed IP {static_ip} belongs to segment {}; use update to change the segment",
                address.segment_id, target_segment.id,
            )));
        }
        if can_apply_expected_allocation(&mut *txn, iface.id, static_ip.address_family()).await? {
            let mut allocation_txn = Transaction::begin_inner(txn).await?;
            let derived_segment;
            let target_segment = match known_target_segment {
                Some(segment) => segment,
                None => {
                    derived_segment =
                        db_network_segment::for_static_address(&mut allocation_txn, static_ip)
                            .await?;
                    &derived_segment
                }
            };
            lock_network_segments_exclusive(
                &mut allocation_txn,
                &[iface.segment_id, target_segment.id],
            )
            .await?;
            lock_for_address_assignment(&mut allocation_txn, iface.id).await?;
            let locked_interface = find_one(&mut allocation_txn, iface.id).await?;
            if can_apply_expected_allocation(
                &mut allocation_txn,
                iface.id,
                static_ip.address_family(),
            )
            .await?
            {
                if options.explicit_fixed_policy {
                    release_parked_for_fixed_address(
                        &mut allocation_txn,
                        mac_address,
                        static_ip,
                        target_segment,
                    )
                    .await?;
                }
                reconcile_existing_preallocation_address(
                    &mut allocation_txn,
                    &locked_interface,
                    static_ip,
                    Some(target_segment),
                )
                .await?;
                allocation_txn.commit().await?;
            } else {
                // A concurrent first allocation won. Release its owner lock
                // before a DHCP caller needs another segment lock.
                allocation_txn.rollback().await?;
            }
        }
    } else {
        reconcile_existing_preallocation_address(txn, &iface, static_ip, known_target_segment)
            .await?;
    }

    // Address eligibility and metadata ownership are separate: an existing
    // allocation must not prevent an unassociated row from gaining its role.
    if options.from_expected_machine {
        update_unassociated_expected_interface_settings(
            txn,
            iface.id,
            Some(options.interface_type),
            options.primary_interface,
        )
        .await?;
    } else {
        if iface.interface_type != options.interface_type {
            set_interface_type(&iface.id, options.interface_type, txn).await?;
        }
        if let Some(primary_interface) = options.primary_interface
            && iface.primary_interface != primary_interface
        {
            set_primary_interface(&iface.id, primary_interface, txn).await?;
        }
    }
    Ok(true)
}

async fn reconcile_existing_preallocation_address(
    txn: &mut PgConnection,
    iface: &MachineInterfaceSnapshot,
    static_ip: IpAddr,
    known_target_segment: Option<&NetworkSegment>,
) -> DatabaseResult<()> {
    let mac_address = iface.mac_address;

    let family = static_ip.address_family();
    let addresses =
        crate::machine_interface_address::find_for_interface(&mut *txn, iface.id).await?;
    let same_family = addresses
        .iter()
        .find(|address| address.address.is_address_family(family));
    // An exact address is not enough when the caller has already resolved its
    // configured segment. Existing rows must agree with both parts of the
    // reservation before the idempotent path succeeds.
    let ensure_target_segment = |target_segment: &NetworkSegment| -> DatabaseResult<()> {
        if iface.segment_id == target_segment.id {
            return Ok(());
        }
        Err(DatabaseError::InvalidArgument(format!(
            "a machine interface already exists for MAC {mac_address} on segment {}; fixed IP {static_ip} belongs to segment {}; use update to change the segment",
            iface.segment_id, target_segment.id,
        )))
    };
    match same_family {
        // An existing static reservation for this family is authoritative:
        // callers must use update to change it.
        Some(address)
            if address.address != static_ip
                && address.allocation_type == AllocationType::Static =>
        {
            return Err(DatabaseError::InvalidArgument(format!(
                "a machine interface already exists for MAC {mac_address} with addresses {:?}; use update to change the IP address",
                iface.addresses,
            )));
        }
        // The requested static reservation is already present; reconciliation
        // still continues below to align interface type/primary flags.
        Some(address)
            if address.address == static_ip
                && address.allocation_type == AllocationType::Static =>
        {
            if let Some(target_segment) = known_target_segment {
                ensure_target_segment(target_segment)?;
            }
        }
        // No same-family static reservation exists. DHCP/SLAAC rows for this
        // family may be replaced, but only after proving the target IP and
        // target segment are safe for this interface.
        _ => {
            if let Some(existing_addr) =
                crate::machine_interface_address::find_by_address(&mut *txn, static_ip).await?
                && existing_addr.id != iface.id
            {
                return Err(DatabaseError::InvalidArgument(format!(
                    "IP address {static_ip} is already allocated to interface {} on segment {}; use 'machine-interfaces assign-address' to reassign it",
                    existing_addr.id, existing_addr.name,
                )));
            }
            let derived_segment;
            let target_segment = match known_target_segment {
                Some(segment) => segment,
                None => {
                    derived_segment =
                        db_network_segment::for_static_address(&mut *txn, static_ip).await?;
                    &derived_segment
                }
            };
            // Do not silently move an existing preallocated interface; changing
            // segment ownership is an explicit update operation.
            ensure_target_segment(target_segment)?;
            // Safe replacement point: same interface, same segment, and no
            // conflicting owner for the requested IP.
            crate::machine_interface_address::assign_static(&mut *txn, iface.id, static_ip).await?;
            sync_hostname_after_address_assignment(
                &mut *txn,
                iface.id,
                target_segment.config.subdomain_id,
            )
            .await?;
        }
    }

    Ok(())
}

/// Create a fixed-address reservation or reconcile an existing row.
///
/// Managed-prefix and segment-type requirements validate configured intent
/// before either path runs. ExpectedMachine only assigns an uninitialized
/// family; role-derived settings may still update an unassociated interface.
/// Generic reservations retain their existing address-replacement behavior.
async fn preallocate_machine_interface_with_options(
    txn: &mut PgConnection,
    mac_address: MacAddress,
    static_ip: IpAddr,
    options: PreallocationOptions,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<()> {
    // Generalized ExpectedInterface declarations require a managed prefix
    // even when the reservation already exists. Legacy callers still resolve
    // lazily so an exact external `(MAC, IP)` row remains idempotent without a
    // `static-assignments` segment.
    let resolved_segment = if options.require_managed_prefix {
        Some(
            db_network_segment::for_managed_static_address(
                &mut *txn,
                static_ip,
                options.segment_type_guard,
            )
            .await?,
        )
    } else {
        None
    };

    // If there's already a matching record for (ip, mac), just return Ok,
    // instead of attempting to insert, getting a duplicate error, and then
    // handling.
    if reconcile_existing_preallocation(
        txn,
        mac_address,
        static_ip,
        options,
        resolved_segment.as_ref(),
    )
    .await?
    {
        return Ok(());
    }

    if let Some(existing_addr) =
        crate::machine_interface_address::find_by_address(&mut *txn, static_ip).await?
    {
        return Err(DatabaseError::InvalidArgument(format!(
            "IP address {static_ip} is already allocated to interface {} on segment {}; use 'machine-interfaces assign-address' to reassign it",
            existing_addr.id, existing_addr.name,
        )));
    }

    let segment = match resolved_segment {
        Some(segment) => segment,
        None => db_network_segment::for_static_address(&mut *txn, static_ip).await?,
    };
    let primary_interface = options
        .primary_interface
        .unwrap_or(options.interface_type != InterfaceType::Bmc);
    let result = if options.from_expected_machine {
        let mut allocation_txn = Transaction::begin_inner(txn).await?;
        lock_network_segment_exclusive(&mut allocation_txn, &segment).await?;
        if options.explicit_fixed_policy {
            release_parked_for_fixed_address(&mut allocation_txn, mac_address, static_ip, &segment)
                .await?;
        }
        let result = create_with_type(
            &mut allocation_txn,
            std::slice::from_ref(&segment),
            &mac_address,
            primary_interface,
            AddressSelectionStrategy::StaticAddress(static_ip),
            options.interface_type,
            retained_window,
        )
        .await;
        match &result {
            Ok(_) => allocation_txn.commit().await?,
            Err(_) => allocation_txn.rollback().await?,
        }
        result
    } else {
        create_with_type(
            txn,
            std::slice::from_ref(&segment),
            &mac_address,
            primary_interface,
            AddressSelectionStrategy::StaticAddress(static_ip),
            options.interface_type,
            retained_window,
        )
        .await
    };
    match result {
        Ok(_) => {
            tracing::info!(
                %mac_address,
                static_ip_address = %static_ip,
                network_segment_id = %segment.id,
                "Pre-allocated static machine interface"
            );
            Ok(())
        }
        Err(DatabaseError::NetworkSegmentDuplicateMacAddress(_)) => {
            // Looks like we might have lost a race with another inserter. Try to
            // uphold our idempotency by re-fetching to reconcile. If the conflicting
            // row carries our `static_ip`, our work is already done!
            // Otherwise return an error.
            if reconcile_existing_preallocation(
                txn,
                mac_address,
                static_ip,
                options,
                Some(&segment),
            )
            .await?
            {
                Ok(())
            } else {
                Err(DatabaseError::internal(format!(
                    "duplicate-MAC error for {mac_address}, but could not reconcile",
                )))
            }
        }
        Err(e) => Err(e),
    }
}

/// Create a data interface with dynamically allocated or explicitly assigned host addresses.
/// See [`create_with_type`] for address selection and error behavior.
pub async fn create(
    txn: &mut PgConnection,
    segments: &[NetworkSegment],
    macaddr: &MacAddress,
    primary_interface: bool,
    address_strategy: AddressSelectionStrategy,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    create_with_type(
        txn,
        segments,
        macaddr,
        primary_interface,
        address_strategy,
        InterfaceType::Data,
        retained_window,
    )
    .await
}

/// Create an interface of `interface_type` with dynamic or static host addresses.
///
/// `Automatic` and `NextAvailableIp` try segments in order, continuing after
/// exhaustion, candidate contention, or exhausted ownership/hostname retries.
/// Candidate contention moves to the next segment without repeating its scan
/// budget. If the last segment is exhausted, earlier contention returns
/// `Internal` with contention and exhaustion details; otherwise exhaustion
/// returns `ResourceExhausted`.
/// Contention on the last segment returns `TryAgain`.
/// Ownership or hostname conflicts use a separate retry budget; exhausting
/// that budget on the last segment returns `Internal`. Other errors return
/// immediately, even after earlier contention.
/// Static assignment uses the containing segment or the `static-assignments` fallback.
/// An existing static address with the same MAC reuses its interface; a different
/// owner returns `AddressAlreadyInUse`.
/// `NextAvailablePrefix` returns `InvalidArgument` before creating an interface.
pub async fn create_with_type(
    txn: &mut PgConnection,
    segments: &[NetworkSegment],
    macaddr: &MacAddress,
    primary_interface: bool,
    address_strategy: AddressSelectionStrategy,
    interface_type: InterfaceType,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let snapshot = match address_strategy {
        AddressSelectionStrategy::NextAvailableIp | AddressSelectionStrategy::Automatic => {
            create_dynamic(
                txn,
                segments,
                macaddr,
                primary_interface,
                interface_type,
                AllocationType::Dhcp,
                None,
            )
            .await
        }
        AddressSelectionStrategy::StaticAddress(addr) => {
            create_static_path(
                txn,
                segments,
                macaddr,
                primary_interface,
                addr,
                interface_type,
            )
            .await
        }
        AddressSelectionStrategy::NextAvailablePrefix(_) => {
            return Err(DatabaseError::InvalidArgument(
                "machine interfaces require host addresses, not whole-prefix allocations"
                    .to_string(),
            ));
        }
    }?;

    restore_retained_boot_interface(txn, snapshot, retained_window).await
}

async fn restore_retained_boot_interface(
    txn: &mut PgConnection,
    mut snapshot: MachineInterfaceSnapshot,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    // Every brand-new row passes through here, whatever created it --
    // dynamic DHCP, a static preallocation, or predicted-interface
    // promotion. A prior row for this MAC may have been deleted with its
    // boot interface id retained; recover the pair onto the new row and
    // consume the retention record.
    if snapshot.boot_interface_id.is_none()
        && let Some(boot_interface_id) = crate::retained_boot_interface::take_by_mac(
            &mut *txn,
            snapshot.mac_address,
            retained_window,
        )
        .await?
    {
        set_boot_interface_id(snapshot.mac_address, &boot_interface_id, &mut *txn).await?;
        snapshot.boot_interface_id = Some(boot_interface_id);
    }
    Ok(snapshot)
}

async fn create_dynamic(
    txn: &mut PgConnection,
    segments: &[NetworkSegment],
    macaddr: &MacAddress,
    primary_interface: bool,
    interface_type: InterfaceType,
    allocation_type: AllocationType,
    parked_for_replacement: Option<IpAddr>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    let mut encountered_contention = false;
    for segments_idx in 0..segments.len() {
        let segment = &segments[segments_idx];
        for _ in 0..HOST_ALLOCATION_MAX_ATTEMPTS {
            let mut allocation_txn = Transaction::begin_inner(txn).await?;

            // DHCP callers choose this lock mode before interface writes. Match it
            // here so IPv4 never needs a shared-to-exclusive upgrade. Exclusive
            // SVI writers also exclude allocations while changing the prefix.
            match segment_lock_mode(segment.prefixes.iter().map(|prefix| &prefix.prefix)) {
                SegmentLockMode::Exclusive => {
                    lock_network_segment_exclusive(&mut allocation_txn, segment).await?;
                }
                SegmentLockMode::Shared => {
                    lock_network_segments_shared(
                        &mut allocation_txn,
                        std::slice::from_ref(&segment.id),
                    )
                    .await?;
                }
            }

            // Trying a Tenant relay must not consume an infrastructure park.
            // If this physical candidate fails, its savepoint restores the park
            // before we try another segment.
            if let Some(parked) = parked_for_replacement
                && segment
                    .config
                    .segment_type
                    .uses_machine_interface_addresses()
            {
                machine_interface_address::release_reserved(
                    &mut allocation_txn,
                    Some(*macaddr),
                    Some(parked),
                )
                .await?;
            }
            let try_next_segment = match try_create_dynamic(
                &mut allocation_txn,
                segment,
                macaddr,
                primary_interface,
                interface_type,
                allocation_type,
            )
            .await
            {
                Ok(interface_id) => {
                    allocation_txn.commit().await?;
                    return Ok(
                        find_by(txn, ObjectColumnFilter::One(IdColumn, &interface_id))
                            .await?
                            .remove(0),
                    );
                }
                Err(err) if err.is_fqdn_conflict() => {
                    // Another simultaneous create got the same FQDN, try again.
                    false
                }
                Err(DatabaseError::AddressAlreadyInUse(_)) => {
                    // Another writer committed an address after selection. Roll
                    // back this attempt and select again.
                    false
                }
                Err(DatabaseError::TryAgain) if segments_idx < segments.len() - 1 => {
                    // This attempt already skipped locked candidates until the
                    // prefix ended or the scan budget ran out. Try the next segment.
                    encountered_contention = true;
                    true
                }
                Err(DatabaseError::ResourceExhausted(_)) if segments_idx < segments.len() - 1 => {
                    true
                }
                Err(DatabaseError::ResourceExhausted(reason)) if encountered_contention => {
                    // Earlier locked candidates may become available, and a
                    // spent scan budget can leave later free addresses unread.
                    allocation_txn.rollback().await?;
                    return Err(DatabaseError::internal(format!(
                        "host address allocation can be retried after earlier lock contention; final segment `{}` ({}) is exhausted: {reason}",
                        segment.config.name, segment.id
                    )));
                }
                Err(err) => {
                    // Return terminal contention, exhaustion, or any other error
                    // after rolling back this attempt.
                    allocation_txn.rollback().await?;
                    return Err(err);
                }
            };

            allocation_txn.rollback().await?;

            if try_next_segment {
                break;
            }
        }
    }

    let segment_list = segments.iter().format_with(", ", |segment, f| {
        f(&format_args!("`{}` ({})", segment.config.name, segment.id))
    });

    Err(DatabaseError::internal(format!(
        "ownership or hostname retries exhausted while allocating machine interface addresses from segments {segment_list}"
    )))
}

/// Create a machine interface with a specific static IP address.
///
/// If the target IP is already allocated to an interface with
/// same MAC, just return the existing interface snapshot.
///
/// Otherwise, if the target IP is allocated to a different MAC,
/// return with an AddressAlreadyInUse error.
async fn create_static_path(
    txn: &mut PgConnection,
    segments: &[NetworkSegment],
    macaddr: &MacAddress,
    primary_interface: bool,
    address: IpAddr,
    interface_type: InterfaceType,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    // For the staic path, we need to be a little forgiving since
    // we expect to allow static assignment even if the requested
    // assignment is outside any network segment as long as
    // there is a "static assignment segment".
    // To identify the owning segment:
    //  - pick a segment whose prefix contains the static IP (we guard against overlap so there could be at most 1)
    //  - otherwise allow the special static-assignments segment
    //  - otherwise return an error
    let segment = segments
                .iter()
                .find(|s| s.prefixes.iter().any(|p| p.prefix.contains(address)))
                .or_else(|| segments.iter().find(|s| s.config.name == crate::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME))
                .ok_or_else(|| DatabaseError::internal(format!(
                    "unable to find network segment that contains requested IP {address} in network segments: {}",
                    segments.iter().map(|s| s.id).join(", "),
                ))
    )?;

    if let Some(existing) = find_by_ip(&mut *txn, address).await? {
        if existing.mac_address == *macaddr {
            return Ok(existing);
        }
        return Err(AddressAlreadyInUseError::active(
            address,
            existing.mac_address,
            existing.segment_id,
            existing.id,
        )
        .into());
    }

    let interface_id = create_inner(
        txn,
        segment,
        macaddr,
        primary_interface,
        &[address],
        AllocationType::Static,
        interface_type,
    )
    .await?;

    Ok(
        find_by(txn, ObjectColumnFilter::One(IdColumn, &interface_id))
            .await?
            .remove(0),
    )
}

/// Allocate one host address per prefix and create the interface in this transaction.
async fn try_create_dynamic(
    // Note: Must be a transaction since we're doing locks
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
    macaddr: &MacAddress,
    primary_interface: bool,
    interface_type: InterfaceType,
    allocation_type: AllocationType,
) -> DatabaseResult<MachineInterfaceId> {
    let allocated_addresses = allocate_addresses_from_segment(txn, segment).await?;

    create_inner(
        txn,
        segment,
        macaddr,
        primary_interface,
        &allocated_addresses,
        allocation_type,
        interface_type,
    )
    .await
}

/// Allocate one IP address from each prefix in the segment.
///
/// For dual-stack segments this means one IPv4 and one IPv6 address. Callers
/// must already hold the segment's exclusive lock when the segment contains
/// IPv6 prefixes, matching the DHCPv6 and SVI writers.
async fn allocate_addresses_from_segment(
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
) -> DatabaseResult<Vec<IpAddr>> {
    let mut addresses = Vec::with_capacity(segment.prefixes.len());
    for prefix in &segment.prefixes {
        addresses.push(allocate_next_ip_with_retry(txn, segment, prefix).await?);
    }
    Ok(addresses)
}

/// Create a machine interface row without inserting address rows.
///
/// This preserves the normal hostname and retained boot-interface behavior for
/// observation-only DHCPv6 paths that must not consume a DHCP allocation.
async fn create_without_addresses(
    txn: &mut PgConnection,
    segment: &NetworkSegment,
    macaddr: &MacAddress,
    primary_interface: bool,
    interface_type: InterfaceType,
    retained_window: Option<chrono::Duration>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    // With no address yet, IP-based naming uses the dormant placeholder.
    let interface_id = insert_named_interface(
        txn,
        segment,
        macaddr,
        primary_interface,
        &[],
        interface_type,
    )
    .await?;

    let snapshot = find_by(&mut *txn, ObjectColumnFilter::One(IdColumn, &interface_id))
        .await?
        .remove(0);

    restore_retained_boot_interface(txn, snapshot, retained_window).await
}

/// Create the actual machine interface once we know what addresses we want.
async fn create_inner(
    txn: &mut PgConnection,
    segment: &NetworkSegment,
    macaddr: &MacAddress,
    primary_interface: bool,
    allocated_addresses: &[IpAddr],
    allocation_type: AllocationType,
    interface_type: InterfaceType,
) -> DatabaseResult<MachineInterfaceId> {
    // Allocation must have produced at least one address for the new interface.
    if allocated_addresses.is_empty() {
        let prefixes = segment.prefixes.iter().map(|p| p.prefix).join(", ");
        return Err(crate::DatabaseError::ResourceExhausted(format!(
            "No IP addresses left in network segment (prefixes: {})",
            prefixes
        )));
    }
    let interface_id = insert_named_interface(
        txn,
        segment,
        macaddr,
        primary_interface,
        allocated_addresses,
        interface_type,
    )
    .await?;
    for address in allocated_addresses {
        machine_interface_address::insert(txn, interface_id, *address, allocation_type).await?;
    }
    Ok(interface_id)
}

async fn insert_named_interface(
    txn: &mut PgConnection,
    segment: &NetworkSegment,
    macaddr: &MacAddress,
    primary_interface: bool,
    allocated_addresses: &[IpAddr],
    interface_type: InterfaceType,
) -> DatabaseResult<MachineInterfaceId> {
    // A brand-new interface has no stored name yet, so the configured strategy
    // assigns one (IP-derived, a new fun name, etc.).
    let ctx = NamingContext {
        mac_address: *macaddr,
        addresses: allocated_addresses,
        current_hostname: None,
        // Brand-new interface: not yet bound to a machine, so serial naming
        // (if configured) uses a temporary IP-based name and switches later.
        machine_id: None,
        is_primary: primary_interface,
        interface_type,
        // The row doesn't exist yet.
        interface_id: None,
        domain_id: segment.config.subdomain_id,
    };
    let hostname = host_naming::hostname_for(txn, &ctx).await?;

    insert_machine_interface(
        txn,
        &segment.id,
        macaddr,
        hostname,
        segment.config.subdomain_id,
        primary_interface,
        interface_type,
    )
    .await
}

/// Select and lock one host candidate; the caller inserts its ownership row.
///
/// Each iteration reads the next gaps between occupied addresses and selects up to
/// `HOST_CANDIDATE_BATCH_SIZE` free candidates. Per-address advisory locks let
/// concurrent IPv4 allocations choose different candidates from the same batch.
/// Returns `ResourceExhausted` when no free candidates remain. After skipping
/// locked candidates, reaching the end or `HOST_CANDIDATE_MAX_SCANS` returns
/// `TryAgain` because those candidates may become available. The caller's insert
/// still checks ownership if another writer committed after our read.
async fn allocate_next_ip_with_retry(
    // Note: Must be a transaction since we're doing locks
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
    prefix: &NetworkPrefix,
) -> DatabaseResult<IpAddr> {
    let mut selector = host_address_candidates::HostAddressCandidates::new(prefix)?;
    for scan in 0..HOST_CANDIDATE_MAX_SCANS {
        let candidates = if let Some((first, last)) = selector.range() {
            // Ownership is global, including reservations parked without an
            // interface. `lead()` pairs occupied addresses with their successors;
            // one query returns the gap boundaries while still reading occupied
            // rows up to the limit. The unique address index can supply the order.
            // Keep the first row to bound the leading gap. The CASE prevents
            // incrementing the maximum IPv6 address, even in an exhausted /128.
            // The prefix snapshot can predate the segment lock. Include the
            // committed SVI in this scan. Ordered inputs let PostgreSQL merge
            // it into the index scan without sorting the whole address range.
            let query = "WITH used(address) AS NOT MATERIALIZED (
                    (SELECT address FROM machine_interface_addresses
                     WHERE address BETWEEN $1::inet AND $2::inet ORDER BY address)
                    UNION ALL
                    (SELECT svi_ip FROM network_prefixes
                     WHERE id = $5 AND svi_ip BETWEEN $1::inet AND $2::inet ORDER BY svi_ip)
                )
                SELECT address, next_address FROM (
                    SELECT address,
                        lead(address) OVER (ORDER BY address) AS next_address,
                        row_number() OVER (ORDER BY address) AS position
                    FROM used
                ) AS occupied
                WHERE position = 1 OR next_address IS NULL
                    OR CASE WHEN address < $2::inet
                        THEN address + 1 < next_address ELSE false END
                ORDER BY address
                LIMIT CASE WHEN (
                    SELECT address FROM used ORDER BY address LIMIT 1
                ) >= $4::inet THEN 1 ELSE $3::bigint END";
            // Allow one marker for the first row and two gaps containing only the
            // gateway or SVI before we have enough candidates. If the leading
            // gap alone fills the batch, avoid scanning the occupied tail.
            let occupied = sqlx::query_as::<_, host_address_candidates::OccupiedAddress>(query)
                .bind(first)
                .bind(last)
                .bind((HOST_CANDIDATE_BATCH_SIZE + 3) as i64)
                .bind(selector.leading_gap_threshold(HOST_CANDIDATE_BATCH_SIZE))
                .bind(prefix.id)
                .fetch_all(txn.as_mut())
                .await
                .map_err(|e| DatabaseError::query(query, e))?;
            selector.select(&occupied, HOST_CANDIDATE_BATCH_SIZE)
        } else {
            Vec::new()
        };

        let Some(&last_candidate) = candidates.last() else {
            if scan > 0 {
                return Err(DatabaseError::TryAgain);
            }
            return Err(DatabaseError::ResourceExhausted(format!(
                "No IP addresses left in prefix {}",
                prefix.prefix
            )));
        };

        // Try to lock an IP (in case multiple allocation requests are happening at once)
        for candidate in candidates {
            if try_lock_ip_candidate(txn, segment, candidate).await? {
                return Ok(candidate);
            }
        }
        selector.advance_past(last_candidate);
    }

    Err(DatabaseError::TryAgain)
}

/// Attempts to acquire a transaction-scoped advisory lock for one IP candidate.
///
/// A successful lock means this transaction "owns" that candidate for the current attempt, which
/// avoids same-IP races across concurrent allocations.
async fn try_lock_ip_candidate(
    // Note: Must be a transaction since we're doing locks
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
    ip: IpAddr,
) -> DatabaseResult<bool> {
    let query = "SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))";
    sqlx::query_scalar::<_, bool>(query)
        .bind(format!("{}:{}", segment.id, ip))
        .fetch_one(txn.as_mut())
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

async fn lock_network_segment_exclusive(
    // Note: Must be a transaction since we're doing locks
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
) -> DatabaseResult<()> {
    lock_network_segments_exclusive(txn.as_mut(), std::slice::from_ref(&segment.id)).await
}

/// Advisory-lock every segment in `segment_ids`, in ascending id order --
/// the allocator convention: segment advisory lock first, then machine
/// interface/address row locks. Must run inside a transaction: the locks are
/// `pg_advisory_xact_lock`-scoped and release on
/// commit or rollback.
pub async fn lock_network_segments_exclusive(
    txn: &mut PgConnection,
    segment_ids: &[NetworkSegmentId],
) -> DatabaseResult<()> {
    let mut ids = segment_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        let query = "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))";
        sqlx::query_scalar::<_, ()>(query)
            .bind(format!("network_segment.{id}"))
            .fetch_one(&mut *txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
    }
    Ok(())
}

/// Try the allocator's segment lock without waiting while the caller holds other locks.
pub(super) async fn try_lock_network_segment_exclusive(
    txn: &mut PgConnection,
    id: NetworkSegmentId,
) -> DatabaseResult<bool> {
    let query = "SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))";
    sqlx::query_scalar(query)
        .bind(format!("network_segment.{id}"))
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Acquire shared segment locks in ascending ID order within a transaction.
/// IPv4 DHCP takes these before interface updates, matching its allocator's
/// shared locks. Callers that can allocate IPv6 must use
/// exclusive locks from the start rather than upgrade shared locks later.
pub async fn lock_network_segments_shared(
    txn: &mut PgConnection,
    segment_ids: &[NetworkSegmentId],
) -> DatabaseResult<()> {
    let mut ids = segment_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        let query = "SELECT pg_advisory_xact_lock_shared(hashtextextended($1::text, 0))";
        sqlx::query_scalar::<_, ()>(query)
            .bind(format!("network_segment.{id}"))
            .fetch_one(&mut *txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
    }
    Ok(())
}

/// Advisory lock mode an allocating transaction holds on a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentLockMode {
    /// Compatible with other IPv4 allocators, which claim candidates with
    /// per-IP try-locks under the shared segment lock.
    Shared,
    /// Required once any prefix is IPv6: the IPv6 allocator reads used
    /// addresses without candidate locks.
    Exclusive,
}

/// Picks the lock mode for `prefixes`. A transaction decides this once, from
/// every prefix it may allocate from, before its first segment lock: every
/// later segment lock it takes requests the same or a weaker mode, so a shared
/// lock is never upgraded.
fn segment_lock_mode<'a>(prefixes: impl IntoIterator<Item = &'a IpNetwork>) -> SegmentLockMode {
    if prefixes.into_iter().any(IpNetwork::is_ipv6) {
        SegmentLockMode::Exclusive
    } else {
        SegmentLockMode::Shared
    }
}

/// Advisory-lock every admin segment exclusively, in ascending id order, for
/// transactions that lock interface rows and then reconcile or delete them in
/// the same transaction. Call it right after opening the transaction so the
/// whole transaction follows the allocator order (segment advisory lock
/// first, then interface and address rows). Later acquisitions of the same
/// keys in the same transaction never wait.
pub async fn lock_all_admin_segments(txn: &mut PgConnection) -> DatabaseResult<()> {
    let segment_ids =
        db_network_segment::list_segment_ids(&mut *txn, Some(NetworkSegmentType::Admin)).await?;
    lock_network_segments_exclusive(txn, &segment_ids).await
}

/// Advisory-lock every admin segment, in ascending id order, in the mode the
/// admin allocators use: shared while every admin prefix is IPv4, exclusive
/// once any admin segment carries an IPv6 prefix. Taken right after opening a
/// transaction that allocates a DPU-backed host link, it makes the allocator's
/// own segment locks re-acquisitions of held keys, so the transaction never
/// requests a segment lock after a row lock and never upgrades one.
pub async fn lock_all_admin_segments_for_allocation(txn: &mut PgConnection) -> DatabaseResult<()> {
    load_and_lock_all_admin_segments(txn).await.map(|_| ())
}

/// The admission gate: its permit count and the semaphore that hands the
/// permits out.
struct AdminLockAdmission {
    permits: usize,
    semaphore: std::sync::Arc<tokio::sync::Semaphore>,
}

static ADMIN_LOCK_ADMISSION: std::sync::OnceLock<AdminLockAdmission> = std::sync::OnceLock::new();

/// Accepted range of the admission permit count. 0 would deadlock every
/// gated flow, and a value at or above the pool size defeats the gate's
/// purpose (the waiters it is meant to keep off connections would all be
/// admitted). The site configuration is validated against it at startup.
pub const ADMIN_LOCK_ADMISSION_PERMIT_RANGE: std::ops::RangeInclusive<usize> = 1..=256;
const DEFAULT_ADMIN_LOCK_ADMISSION_PERMITS: usize = 16;

/// The permit count: the configured value, else the `ADMIN_LOCK_ADMISSION`
/// environment variable clamped to the accepted range, else the default.
fn admin_lock_admission_permit_count(
    configured: Option<usize>,
    environment: Option<&str>,
) -> usize {
    configured
        .or_else(|| environment?.parse().ok())
        .map(|permits| {
            permits.clamp(
                *ADMIN_LOCK_ADMISSION_PERMIT_RANGE.start(),
                *ADMIN_LOCK_ADMISSION_PERMIT_RANGE.end(),
            )
        })
        .unwrap_or(DEFAULT_ADMIN_LOCK_ADMISSION_PERMITS)
}

fn new_admin_lock_admission(configured: Option<usize>) -> AdminLockAdmission {
    let environment = std::env::var("ADMIN_LOCK_ADMISSION").ok();
    let permits = admin_lock_admission_permit_count(configured, environment.as_deref());
    AdminLockAdmission {
        permits,
        semaphore: std::sync::Arc::new(tokio::sync::Semaphore::new(permits)),
    }
}

fn admin_lock_admission_gate() -> &'static AdminLockAdmission {
    ADMIN_LOCK_ADMISSION.get_or_init(|| new_admin_lock_admission(None))
}

/// Sets the admission permit count from the parsed site configuration.
/// Called once during server startup, before any gated flow runs; the first
/// value wins, and a later differing value is logged and ignored.
pub fn configure_admin_lock_admission(permits: Option<usize>) {
    let gate = new_admin_lock_admission(permits);
    let requested = gate.permits;
    if ADMIN_LOCK_ADMISSION.set(gate).is_err() && admin_lock_admission_permits() != requested {
        tracing::warn!(
            requested_permit_count = requested,
            active_permit_count = admin_lock_admission_permits(),
            "admin-lock admission permits are already set; keeping the active count"
        );
    }
}

/// The permit count of the admission gate, so a caller that holds one permit
/// per in-flight operation can bound its own concurrency below it.
pub fn admin_lock_admission_permits() -> usize {
    admin_lock_admission_gate().permits
}

/// Admission gate for the flows that may wait on the admin-segment advisory
/// locks. Without it, every waiter parks *inside* an open transaction and
/// pins a pool connection while blocked on the lock, and at fleet scale that
/// queue exhausts Postgres `max_connections`. Acquire this permit BEFORE
/// opening the transaction and hold it until commit/rollback, so excess
/// waiters queue in memory instead of on connections. Permits:
/// `admin_lock_admission_permits` in the site configuration, else the
/// `ADMIN_LOCK_ADMISSION` env var, default 16.
pub async fn admin_lock_admission() -> tokio::sync::OwnedSemaphorePermit {
    admin_lock_admission_gate()
        .semaphore
        .clone()
        .acquire_owned()
        .await
        .expect("admin-lock admission semaphore is never closed")
}

/// The SVI writer holds the segment's exclusive allocator lock through the
/// prefix update, including when it uses the designated third address.
pub(super) async fn allocate_svi_ip(
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
) -> DatabaseResult<(NetworkPrefixId, IpAddr)> {
    let dhcp_handler = UsedAdminNetworkIpResolver {
        segment_id: segment.id,
    };

    let mut addresses_allocator = IpAllocator::new(
        txn.as_mut(),
        segment,
        dhcp_handler,
        AddressSelectionStrategy::NextAvailableIp,
    )
    .await?;
    match addresses_allocator.next() {
        Some((id, Ok(address))) => Ok((id, address.ip())),
        Some((_, Err(err))) => Err(err),
        _ => Err(DatabaseError::ResourceExhausted(format!(
            "SVI IP not found for {}.",
            segment.id
        ))),
    }
}

/// Find a single machine_interface by IP, while locking the machine_interfaces and
/// machine_interface_addresses rows via FOR UPDATE.
pub async fn find_optional_for_update_by_ip(
    txn: &mut PgConnection,
    remote_ip: IpAddr,
) -> Result<Option<MachineInterfaceSnapshot>, DatabaseError> {
    // Keep `mi` before `mia`: expiry and allocation lock the interface before
    // its addresses. `discovery_ip_lookup_locks_interface_before_address`
    // protects this order.
    let query = r#"
        SELECT mi.id
        FROM machine_interface_addresses mia
        JOIN machine_interfaces mi ON mi.id = mia.interface_id
        WHERE mia.address = $1::inet
        FOR UPDATE OF mi
    "#;
    let interface_ids: Vec<(MachineInterfaceId,)> = sqlx::query_as(query)
        .bind(remote_ip)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    match interface_ids.as_slice() {
        [] => Ok(None),
        [(interface_id,)] => {
            // Assignment locks the interface before its address rows. The address
            // may have been replaced while we waited, so recheck this exact owner
            // before accepting it as the discovery source.
            let query = "SELECT interface_id FROM machine_interface_addresses
                WHERE interface_id = $1 AND address = $2::inet FOR UPDATE";
            let owner = sqlx::query_scalar::<_, MachineInterfaceId>(query)
                .bind(interface_id)
                .bind(remote_ip)
                .fetch_optional(&mut *txn)
                .await
                .map_err(|e| DatabaseError::query(query, e))?;
            if owner.is_none() {
                return Ok(None);
            }
            find_one(txn, *interface_id).await.map(Some)
        }
        // The address uniqueness constraint makes this unreachable on a valid schema. Keep the
        // guard so discovery fails closed if database invariants are bypassed.
        _ => Err(DatabaseError::internal(format!(
            "multiple machine interfaces map to discovery IP {remote_ip}"
        ))),
    }
}

/// Find a single machine_interface by IP, while locking the machine_interfaces and
/// machine_interface_addresses rows via FOR UPDATE.
pub async fn find_for_update_by_ip(
    txn: &mut PgConnection,
    remote_ip: IpAddr,
) -> Result<MachineInterfaceSnapshot, DatabaseError> {
    find_optional_for_update_by_ip(txn, remote_ip)
        .await?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "machine_interface for discovery IP",
            id: remote_ip.to_string(),
        })
}

/// Find and lock an interface only when an allocated instance IP identifies one instance on the
/// same machine.
///
/// The source address, instance, and interface ownership are resolved in one query so the
/// caller-provided interface ID is only a selector within the source-derived machine. If the
/// address belongs to more than one instance, there is not enough trusted context to select a
/// machine and discovery fails closed. The selected machine interface and instance are locked;
/// address ownership is checked in the same statement but its rows are not locked. Production
/// inserts take an exclusive `instance_addresses` table lock, which conflicts with this query's
/// access-share lock until the discovery transaction finishes. A concurrent
/// release may remove the address after this statement's snapshot, but it
/// cannot redirect the selection to another instance; the selected instance
/// and interface rows remain locked.
pub async fn find_for_update_if_matches_instance_ip(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    remote_ip: IpAddr,
) -> Result<Option<MachineInterfaceSnapshot>, DatabaseError> {
    static QUERY: &str = concat!(
        machine_interface_snapshot_query!(),
        r#"
        JOIN instances i ON i.machine_id = mi.machine_id
        WHERE mi.id = $1
          AND EXISTS (
              SELECT 1
              FROM instance_addresses matching_address
              WHERE matching_address.instance_id = i.id
                AND matching_address.address = $2::inet
          )
          AND NOT EXISTS (
              SELECT 1
              FROM instance_addresses owner
              WHERE owner.address = $2::inet
                AND owner.instance_id != i.id
          )
        FOR UPDATE OF mi, i
        "#,
    );
    let mut interfaces: Vec<MachineInterfaceSnapshot> = sqlx::query_as(QUERY)
        .bind(interface_id)
        .bind(remote_ip)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;

    match interfaces.len() {
        0 => Ok(None),
        1 => Ok(interfaces.pop()),
        _ => Err(DatabaseError::internal(format!(
            "multiple instances map discovery IP {remote_ip} to interface {interface_id}"
        ))),
    }
}

/// insert_machine_interface inserts a new machine interface record
/// into the database, returning the newly minted MachineInterfaceId
/// for the corresponding record.
async fn insert_machine_interface(
    txn: &mut PgConnection,
    segment_id: &NetworkSegmentId,
    mac_address: &MacAddress,
    hostname: String,
    domain_id: Option<DomainId>,
    is_primary_interface: bool,
    interface_type: InterfaceType,
) -> DatabaseResult<MachineInterfaceId> {
    if let Some(domain_id) = domain_id {
        crate::dns::domain::lock_live_for_reference(txn, domain_id).await?;
    }

    let query = "INSERT INTO machine_interfaces
        (segment_id, mac_address, hostname, domain_id, primary_interface, interface_type)
        VALUES
        ($1::uuid, $2::macaddr, $3::varchar, $4::uuid, $5::bool, $6::interface_type) RETURNING id";

    let (interface_id,): (MachineInterfaceId,) = sqlx::query_as(query)
        .bind(segment_id)
        .bind(mac_address)
        .bind(hostname)
        .bind(domain_id)
        .bind(is_primary_interface)
        .bind(interface_type)
        .fetch_one(txn)
        .await
        .map_err(|err: sqlx::Error| match err {
            sqlx::Error::Database(e) if e.constraint() == Some(SQL_VIOLATION_DUPLICATE_MAC) => {
                DatabaseError::NetworkSegmentDuplicateMacAddress(*mac_address)
            }
            sqlx::Error::Database(e)
                if e.constraint() == Some(SQL_VIOLATION_ONE_PRIMARY_INTERFACE) =>
            {
                DatabaseError::OnePrimaryInterface
            }
            _ => DatabaseError::query(query, err),
        })?;

    Ok(interface_id)
}

/// Reads interface snapshots matching `filter`, including BMC interfaces.
/// Addresses and DHCP vendor strings are included; result order is unspecified.
/// This read performs no refresh or mutation and propagates database failures.
pub async fn find_by<'a, C: ColumnInfo<'a, TableType = MachineInterfaceSnapshot>>(
    txn: impl DbReader<'_>,
    filter: ObjectColumnFilter<'a, C>,
) -> Result<Vec<MachineInterfaceSnapshot>, DatabaseError> {
    let mut query = FilterableQueryBuilder::new(machine_interface_snapshot_query!())
        .filter_relation(&filter, Some("mi"));
    let interfaces = query
        .build_query_as::<MachineInterfaceSnapshot>()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))?;
    Ok(interfaces)
}

pub async fn get_machine_interface_primary(
    machine_id: &MachineId,
    conn: impl DbReader<'_>,
) -> DatabaseResult<MachineInterfaceSnapshot> {
    find_by_machine_ids(conn, &[*machine_id])
        .await?
        .remove(machine_id)
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "interface",
            id: machine_id.to_string(),
        })?
        .into_iter()
        .filter(|m_intf| m_intf.primary_interface)
        .collect::<Vec<MachineInterfaceSnapshot>>()
        .pop()
        .ok_or_else(|| {
            DatabaseError::internal(format!("Couldn't find primary interface for {machine_id}."))
        })
}

/// Move an entry from predicted_machine_interfaces to machine_interfaces, using the given relay IP
/// to know what network segment to assign.
///
/// The caller must acquire `locked_segment_ids` exclusively, including every
/// admin segment, before updating interface rows. Reject a relay segment that
/// appeared after that lookup so later DHCP allocation cannot lock it out of order.
pub async fn move_predicted_machine_interface_to_machine(
    txn: &mut PgConnection,
    predicted_machine_interface: &PredictedMachineInterface,
    relay_ip: IpAddr,
    retained_window: Option<chrono::Duration>,
    locked_segment_ids: &[NetworkSegmentId],
    preserved_family: Option<IpAddressFamily>,
) -> Result<(), DatabaseError> {
    tracing::info!(
        machine_id=%predicted_machine_interface.machine_id,
        mac_address=%predicted_machine_interface.mac_address,
        relay_ip_address = %relay_ip,
        "Got DHCP from predicted machine interface, moving to machine"
    );
    let selected = crate::network_segment::for_relay(&mut *txn, relay_ip).await?;
    let mac = predicted_machine_interface.mac_address;
    let network_segment = match selected {
        Some(segment)
            if segment.config.segment_type
                == predicted_machine_interface.expected_network_segment_type =>
        {
            segment
        }
        mismatch => {
            let reason = match &mismatch {
                Some(segment) => format!(
                    "Got DHCP for predicted interface with MAC address {mac} on network segment {} ({}), which is not of the expected type {}",
                    segment.id,
                    segment.config.segment_type,
                    predicted_machine_interface.expected_network_segment_type,
                ),
                None => format!("No network segment defined for relay address: {relay_ip}"),
            };
            if let Some(family) = preserved_family
                && let Some(parked) = parked_address_for_initial_dhcp(txn, mac, family).await?
            {
                return Err(DatabaseError::FailedPrecondition(format!(
                    "cannot restore parked address {parked} for MAC {mac}: {reason}"
                )));
            }
            return Err(if mismatch.is_some() {
                DatabaseError::internal(reason)
            } else {
                DatabaseError::FailedPrecondition(reason)
            });
        }
    };

    if !locked_segment_ids.contains(&network_segment.id) {
        return Err(DatabaseError::FailedPrecondition(format!(
            "network segment {} changed before predicted interface promotion",
            network_segment.id,
        )));
    }

    let existing_row =
        self::find_by_mac_address(&mut *txn, predicted_machine_interface.mac_address)
            .await?
            .into_iter()
            .find(|machine_interface| machine_interface.segment_id == network_segment.id);

    if let Some(machine_id) = existing_row
        .as_ref()
        .and_then(|machine_interface| machine_interface.machine_id.as_ref())
    {
        if machine_id.ne(&predicted_machine_interface.machine_id) {
            tracing::error!(
                %machine_id,
                "Can't migrate predicted_machine_interface to machine_interface: one already exists with this MAC address"
            );
            return Err(DatabaseError::NetworkSegmentDuplicateMacAddress(
                predicted_machine_interface.mac_address,
            ));
        }
        // To even get here, the interface must have been attached to the
        // machine through some path that didn't clean up the prediction --
        // think a concurrent DHCP for the same MAC, or an attach flow that
        // doesn't know predictions exist. There's nothing left to migrate,
        // so just finish the bookkeeping below and remove the prediction.
        tracing::warn!(
            %machine_id,
            "Bug: trying to move predicted_machine_interface to machine_interface, but it's already a part of this machine? Will proceed anyway."
        );
    }

    let (machine_interface_id, current_boot_interface_id, current_primary, row_created_here) =
        match existing_row {
            // This host has already DHCP'd once and created a machine_interface;
            // we will migrate it below.
            Some(machine_interface_snapshot) => (
                machine_interface_snapshot.id,
                machine_interface_snapshot.boot_interface_id,
                machine_interface_snapshot.primary_interface,
                false,
            ),
            None => {
                // This host has never DHCP'd before, create only the interface
                // identity. The DHCP handler allocates the requested address
                // family after promotion.
                let machine_interface = create_without_addresses(
                    txn,
                    &network_segment,
                    &predicted_machine_interface.mac_address,
                    predicted_machine_interface.primary_interface,
                    InterfaceType::Data,
                    retained_window,
                )
                .await?;
                (
                    machine_interface.id,
                    machine_interface.boot_interface_id,
                    machine_interface.primary_interface,
                    true,
                )
            }
        };

    // Land the declared boot interface as we promote: the prediction holds the
    // host's declared `ExpectedInterface.primary`, so a promoted interface is primary
    // exactly when it was declared. (An anonymous row found here keeps whatever
    // flag DHCP set, so reconcile it to the declaration.) Done before association
    // so a row reaches its machine already carrying the right flag.
    if current_primary != predicted_machine_interface.primary_interface {
        set_primary_interface(
            &machine_interface_id,
            predicted_machine_interface.primary_interface,
            &mut *txn,
        )
        .await?;
    }

    // A primary prediction takes over as the host's sole primary: demote any
    // current primary (e.g. the DPU admin link on a managed-DPU host that boots from
    // a declared integrated NIC) before this row joins the machine, so the two
    // never collide on `one_primary_interface_per_machine`.
    if predicted_machine_interface.primary_interface {
        demote_primary_interfaces_for_machine(&predicted_machine_interface.machine_id, txn).await?;
    }

    // Take either the newly-created interface or the anonymous one we found, and associate it with
    // this machine.
    associate_interface_with_machine(
        &machine_interface_id,
        MachineInterfaceAssociation::Machine(predicted_machine_interface.machine_id),
        txn,
    )
    .await?;

    if predicted_machine_interface
        .machine_id
        .machine_type()
        .is_dpu()
    {
        // Site Explorer is the trusted source for a DPU's OOB MAC. Preserve that trust when DHCP
        // materializes the predicted row so anonymous DiscoverMachine can authenticate the DPU on
        // its first attempt without being allowed to claim an arbitrary existing machine.
        associate_interface_with_dpu_machine(
            &machine_interface_id,
            &predicted_machine_interface.machine_id,
            txn,
        )
        .await?;
    }

    // Resolve the promoted row's boot interface id. The prediction's value
    // comes from the live report and outranks an existing row value: that
    // row may have been created from a static preallocation (an
    // ExpectedMachine `fixed_ip` recorded while the prediction was pending)
    // and recovered an older retained id. The retention record is consumed
    // either way (creation already consumed it, or the take here does):
    // from here on the MAC has a `machine_interfaces` row for explorations
    // to keep up to date.
    let retained_boot_interface_id = if row_created_here {
        // Creation already consumed the record; any recovered value is on
        // the row (`current_boot_interface_id`).
        None
    } else {
        crate::retained_boot_interface::take_by_mac(
            &mut *txn,
            predicted_machine_interface.mac_address,
            retained_window,
        )
        .await?
    };
    let predicted_boot_interface_id = predicted_machine_interface.boot_interface_id.clone();
    let resolved_boot_interface_id = predicted_boot_interface_id
        .or(current_boot_interface_id.clone())
        .or(retained_boot_interface_id);
    if let Some(boot_interface_id) = resolved_boot_interface_id
        && current_boot_interface_id.as_deref() != Some(boot_interface_id.as_str())
    {
        set_boot_interface_id(
            predicted_machine_interface.mac_address,
            &boot_interface_id,
            &mut *txn,
        )
        .await?;
    }

    crate::predicted_machine_interface::delete(predicted_machine_interface, txn).await?;
    Ok(())
}

/// Finds or creates the host admin interface from the DPU's topology MAC.
///
/// IPv6-only segments are eligible only when admin FNN is enabled. Segments with an IPv4
/// prefix must have an IPv4 gateway. Existing candidate ownership and static addresses are
/// preserved; an addressless static interface may move to a single eligible segment.
/// Duplicate MAC rows and ownership on another managed segment are errors.
///
/// The caller must keep the transaction open through host association and address repair.
/// This operation associates the interface with the DPU and may update its segment and DNS
/// domain. Allocation takes segment locks before interface/address row locks.
///
/// Discovery already knows the candidate admin segments. Resolving them through synthetic
/// DHCP relays would let unrelated DHCPv6 link-address metadata override that selection.
pub async fn create_host_machine_dpu_interface_proactively(
    txn: &mut PgConnection,
    hardware_info: Option<&HardwareInfo>,
    dpu_id: &MachineId,
    admin_fnn_enabled: bool,
    retained_window: Option<chrono::Duration>,
) -> Result<MachineInterfaceSnapshot, DatabaseError> {
    let mut admin_networks = crate::network_segment::admin(&mut *txn).await?;
    // IPv6 FNN admin prefixes omit a gateway because the DPU provides the SVI and router
    // advertisements. That does not remove the gateway requirement from an IPv4 sibling.
    admin_networks.retain(|network| {
        !network.prefixes.is_empty()
            && network
                .prefixes
                .iter()
                .all(|prefix| prefix.prefix.is_ipv6() || prefix.gateway.is_some())
            && (admin_fnn_enabled
                || network
                    .prefixes
                    .iter()
                    .any(|prefix| prefix.prefix.is_ipv4()))
    });
    if admin_networks.is_empty() {
        return Err(DatabaseError::AdminNetworkNotConfigured);
    }

    // Host mac is stored at DPU topology data.
    let host_mac = hardware_info
        .map(|x| x.factory_mac_address())
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "Hardware Info",
            id: dpu_id.to_string(),
        })??;

    let mut interfaces = find_by_mac_address(&mut *txn, host_mac).await?;
    let admin_families = |segment_id: Option<NetworkSegmentId>| {
        admin_networks
            .iter()
            .filter(|segment| segment_id.is_none_or(|id| segment.id == id))
            .flat_map(|segment| &segment.prefixes)
            .map(|prefix| prefix.prefix.address_family())
            .collect::<Vec<_>>()
    };
    let machine_interface = match interfaces.len() {
        0 => {
            check_dpu_host_link_allocation(txn, host_mac, &admin_families(None), None).await?;
            // Every eligible candidate must allow dynamic allocation. Selecting an available
            // Dynamic pool must not bypass another candidate's reservation requirement.
            for segment in &admin_networks {
                validate_dynamic_allocation(segment, host_mac)?;
            }
            create(
                txn,
                &admin_networks,
                &host_mac,
                true,
                AddressSelectionStrategy::Automatic,
                retained_window,
            )
            .await?
        }
        1 => {
            let mut interface = interfaces.remove(0);
            // A central DHCP request might already have marked the address
            // before discovery learned this is the DPU's host PF. Serialize
            // adoption with that write; do not adopt its MAC-bound ownership.
            lock_for_address_assignment(txn, interface.id).await?;
            let query = "SELECT EXISTS (SELECT 1 FROM machine_interface_addresses
                WHERE interface_id = $1 AND reserved_by_mac IS NOT NULL)";
            if sqlx::query_scalar(query)
                .bind(interface.id)
                .fetch_one(&mut *txn)
                .await
                .map_err(|error| DatabaseError::query(query, error))?
            {
                return Err(preserved_on_dpu_host_link(host_mac));
            }
            reconcile_interface_segment_candidates(
                txn,
                &mut interface,
                &admin_networks,
                DatabaseError::internal,
            )
            .await?;
            check_dpu_host_link_allocation(
                txn,
                host_mac,
                &admin_families(Some(interface.segment_id)),
                Some(interface.id),
            )
            .await?;
            interface
        }
        count => {
            tracing::warn!(
                mac_address = %host_mac,
                matching_interface_count = count,
                expected_interface_count = 1,
                "Unexpected number of host admin interfaces for DPU topology MAC",
            );
            return Err(DatabaseError::NetworkSegmentDuplicateMacAddress(host_mac));
        }
    };
    associate_interface_with_dpu_machine(&machine_interface.id, dpu_id, txn).await?;

    Ok(machine_interface)
}

fn preserved_on_dpu_host_link(mac: MacAddress) -> DatabaseError {
    DatabaseError::FailedPrecondition(format!(
        "cannot preserve an address on DPU-served host admin interface {mac}: its DHCP address can move to another MAC on primary-DPU failover"
    ))
}

/// Unlike central DHCP, DPU host-link allocation is driven by topology. Check
/// the declaration only for a family this link is about to initialize.
async fn check_dpu_host_link_allocation<DB>(
    txn: &mut DB,
    mac: MacAddress,
    families: &[IpAddressFamily],
    interface_id: Option<MachineInterfaceId>,
) -> DatabaseResult<()>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    // Match DHCP's BMC-first ownership without taking inventory locks after
    // discovery has locked the segment and interface.
    let expected = match crate::expected_machine::find_by_bmc_mac_address(&mut *txn, mac).await? {
        Some(owner) => owner,
        None => {
            let Some(owner) =
                crate::expected_machine::find_by_interface_mac_address(&mut *txn, mac).await?
            else {
                return Ok(());
            };
            owner
        }
    };
    for &family in families {
        if expected
            .interface_for_initial_allocation(mac, family)
            .is_some_and(|interface| {
                interface.ip_allocation == Some(ExpectedInterfaceIpAllocation::Preserved)
            })
        {
            if let Some(id) = interface_id
                && !can_apply_expected_allocation(&mut *txn, id, family).await?
            {
                continue;
            }
            return Err(preserved_on_dpu_host_link(mac));
        }
    }
    Ok(())
}

/// Reconciles host-owned admin interfaces so DPU-backed links only own DHCP addresses when active.
///
/// When the primary admin interface is DPU-backed, that interface owns the host-visible admin
/// DHCP addresses and all other DPU-backed admin links are dormant. When the primary admin
/// interface is a non-DPU host NIC, every DPU-backed admin link is dormant and this helper only
/// cleans up stale DHCP rows on those DPU-backed links.
///
/// When a DPU-backed admin link is active, its DHCP is expected to be served only by the primary
/// DPU's `forge-dhcp-server`, from the host config generated by
/// `get_managed_host_network_config`.
/// The central Kea + `carbide-dhcp` path must not answer for these links. Under that invariant it
/// is safe to move a DHCP address row between same-segment DPU-backed host interfaces when the
/// primary DPU changes: the DPU-side server reads the active config instead of consulting a
/// MAC-keyed lease database, and the move preserves the host's admin IP without needing spare pool
/// capacity.
///
/// If DPU-backed admin DHCP can ever reach Kea, do not rely on this row move alone. Kea lease/cache
/// state must be synchronized, or reconciliation should allocate a new primary address before
/// deleting the old primary's DHCP address.
///
/// Lock order: the unlocked pass only reads. When it finds a repair to make,
/// the locked pass takes every admin segment advisory lock (in the
/// allocators' mode) and then the host's interface and address row locks, so
/// a transaction that may reach the locked pass must not already hold
/// interface, address, or machine row locks. Call this first in a short
/// transaction that commits right after it (`reconcile_admin_addresses_after_commit`),
/// or after `lock_all_admin_segments`.
///
/// Returns `true` only when the externally visible active admin config changed. Dormant-interface
/// cleanup is persisted but intentionally returns `false` by itself.
pub async fn reconcile_admin_addresses_for_host(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<bool> {
    Ok(
        match reconcile_admin_addresses(txn, host_machine_id).await? {
            AdminReconcile::NoAdminInterfaces => false,
            AdminReconcile::Done {
                active_config_changed,
            } => active_config_changed,
        },
    )
}

/// What a reconcile pass found for the host.
enum AdminReconcile {
    /// The host owns no admin interface. For a host whose DPU link the caller
    /// just committed, its machine id was renamed or the host deleted since.
    NoAdminInterfaces,
    /// The host was reconciled; whether the active admin config changed.
    Done { active_config_changed: bool },
}

async fn reconcile_admin_addresses(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<AdminReconcile> {
    // Most calls find nothing to repair; deciding that from an unlocked
    // snapshot keeps them off the admin segment locks. The locked pass
    // re-reads and recomputes from the locked rows, so a stale answer here
    // costs the lock or defers the repair to the next call.
    let interfaces = find_host_admin_interfaces(txn, host_machine_id).await?;
    if interfaces.is_empty() {
        return Ok(AdminReconcile::NoAdminInterfaces);
    }
    if !has_dpu_backed_host_link(&interfaces) {
        return Ok(AdminReconcile::Done {
            active_config_changed: false,
        });
    }
    let segments = load_admin_segments(txn).await?;
    if !admin_addresses_need_repair(
        txn,
        host_machine_id,
        &segments_by_id(&segments),
        &interfaces,
    )
    .await?
    {
        return Ok(AdminReconcile::Done {
            active_config_changed: false,
        });
    }

    repair_admin_addresses_for_host(txn, host_machine_id).await
}

/// Reconciles a host's admin addresses in a transaction of its own on `pool`
/// and bumps the host's visible network config when the active config
/// changed. For callers that have already committed the rows the reconcile
/// reads, so the locked pass holds no row lock when it takes the segment
/// locks. A transient failure (`is_transient_reconcile_failure`) is retried
/// after 50 ms and again after 100 ms, three attempts in all. If the last attempt fails
/// transiently too, the host's BMC endpoint is flagged for exploration, so
/// the next Site Explorer iteration revisits the host and retries the
/// repair; a permanent failure leaves the endpoint alone, since repeating
/// the reconcile cannot fix it. The error is returned for the caller to
/// count. The call has no deadline of its own. A caller that drops it, as at
/// a deadline, discards the connection in use instead of returning it to the
/// pool.
///
/// Returns whether the active admin config changed.
pub async fn reconcile_admin_addresses_after_commit(
    pool: &sqlx::PgPool,
    host_machine_id: &MachineId,
    instrumentation: &carbide_instrument::Instrumentation,
) -> DatabaseResult<bool> {
    const RECONCILE_ATTEMPTS: u32 = 3;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

    let mut result =
        reconcile_admin_addresses_in_own_transaction(pool, host_machine_id, instrumentation).await;
    for retry in 1..RECONCILE_ATTEMPTS {
        if !result.as_ref().is_err_and(is_transient_reconcile_failure) {
            break;
        }
        tokio::time::sleep(RETRY_DELAY * retry).await;
        result =
            reconcile_admin_addresses_in_own_transaction(pool, host_machine_id, instrumentation)
                .await;
    }
    if let Err(reconcile_error) = &result
        && is_transient_reconcile_failure(reconcile_error)
        && let Err(error) = request_host_exploration(pool, host_machine_id, instrumentation).await
    {
        tracing::warn!(
            %host_machine_id,
            error = %error,
            "could not request exploration of the host after its admin address reconcile failed"
        );
    }
    result
}

/// Whether a failed reconcile can succeed on a retry without the rows
/// changing first: an allocation that lost a lock race, a network config
/// bump that lost every swap, or a transaction Postgres aborted for a
/// deadlock or serialization failure. Pool and connection errors stay
/// permanent: flagging the host for exploration needs a connection too.
fn is_transient_reconcile_failure(error: &DatabaseError) -> bool {
    matches!(
        error,
        DatabaseError::TryAgain | DatabaseError::NetworkConfigVersionChanged { .. }
    ) || error.is_retryable_transaction_error()
}

/// Flags the host's BMC endpoint so the next Site Explorer iteration revisits
/// the host and retries the reconcile.
async fn request_host_exploration(
    pool: &sqlx::PgPool,
    host_machine_id: &MachineId,
    instrumentation: &carbide_instrument::Instrumentation,
) -> DatabaseResult<()> {
    let mut session = crate::DbSessionGuard::acquire(pool).await?;
    let mut txn = Transaction::begin_inner(session.as_pgconn())
        .await?
        .with_instrumentation(instrumentation);
    match crate::explored_endpoints::request_exploration_for_machine(
        host_machine_id,
        txn.as_pgconn(),
    )
    .await
    {
        Ok(()) => {
            txn.commit().await?;
            session.return_to_pool();
            Ok(())
        }
        Err(error) => {
            txn.rollback_or_log("exploration request after admin address reconcile")
                .await;
            session.return_to_pool();
            Err(error)
        }
    }
}

async fn reconcile_admin_addresses_in_own_transaction(
    pool: &sqlx::PgPool,
    host_machine_id: &MachineId,
    instrumentation: &carbide_instrument::Instrumentation,
) -> DatabaseResult<bool> {
    let mut session = crate::DbSessionGuard::acquire(pool).await?;
    let mut txn = Transaction::begin_inner(session.as_pgconn())
        .await?
        .with_instrumentation(instrumentation);
    match reconcile_admin_addresses_and_network_config(txn.as_pgconn(), host_machine_id).await {
        Ok(active_config_changed) => {
            txn.commit().await?;
            session.return_to_pool();
            Ok(active_config_changed)
        }
        Err(error) => {
            txn.rollback_or_log("admin address reconcile after commit")
                .await;
            session.return_to_pool();
            Err(error)
        }
    }
}

/// Runs the reconcile and, when the active admin config changed, bumps the
/// host's network config version so DPU agents fetch the new config.
async fn reconcile_admin_addresses_and_network_config(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<bool> {
    let active_config_changed = match reconcile_admin_addresses(txn, host_machine_id).await? {
        AdminReconcile::NoAdminInterfaces => {
            tracing::warn!(
                %host_machine_id,
                "host has no admin interfaces to reconcile"
            );
            return Ok(false);
        }
        AdminReconcile::Done {
            active_config_changed,
        } => active_config_changed,
    };
    if active_config_changed {
        bump_network_config_version(txn, host_machine_id).await?;
    }
    Ok(active_config_changed)
}

/// Attempts of the read-then-swap that republishes a host's network config.
const NETWORK_CONFIG_BUMP_ATTEMPTS: usize = 3;

/// Republishes the host's current network config under a new version. The
/// version is read without a lock, so a concurrent writer can advance it
/// between the read and the swap; the repaired rows stay locked in this
/// transaction, so the read and swap are simply repeated instead of rolling
/// the repair back. Losing every attempt is transient
/// (`NetworkConfigVersionChanged`): the caller retries the reconcile or flags
/// the host for exploration.
async fn bump_network_config_version(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<()> {
    for _ in 0..NETWORK_CONFIG_BUMP_ATTEMPTS {
        let (network_config, network_config_version) =
            crate::machine::get_network_config(&mut *txn, host_machine_id)
                .await?
                .take();
        if let crate::ConditionalWrite::Applied(()) = crate::machine::try_update_network_config(
            &mut *txn,
            host_machine_id,
            network_config_version,
            &network_config,
        )
        .await?
        {
            return Ok(());
        }
    }
    Err(DatabaseError::NetworkConfigVersionChanged {
        machine_id: *host_machine_id,
        attempts: NETWORK_CONFIG_BUMP_ATTEMPTS,
    })
}

/// Whether the locked pass would write or fail, judged from an unlocked
/// snapshot. Every condition is the predicate the locked pass decides its
/// writes and errors with, applied to this snapshot.
async fn admin_addresses_need_repair(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
    segments_by_id: &HashMap<NetworkSegmentId, &NetworkSegment>,
    interfaces: &[AdminInterfaceForReconcile],
) -> DatabaseResult<bool> {
    let primary = match primary_admin_interface(txn, host_machine_id, segments_by_id, interfaces)
        .await?
    {
        PrimaryAdminInterface::DpuBacked { index, segment } => Some((&interfaces[index], segment)),
        PrimaryAdminInterface::NotDpuBacked => None,
        PrimaryAdminInterface::Broken(_) => return Ok(true),
    };

    if let Some((primary, segment)) = primary
        && (families_missing_on_primary(primary, segment)
            .next()
            .is_some()
            || primary.addresses.is_empty())
    {
        return Ok(true);
    }

    if dormant_links(interfaces).any(has_dhcp_address) {
        return Ok(true);
    }

    // No address change is pending, so the names the locked pass would derive
    // follow from this snapshot. The preview derives them without the writes
    // a strategy makes when it assigns a name.
    for interface in dormant_links(interfaces).filter(|interface| interface.addresses.is_empty()) {
        let hostname = host_naming::preview_hostname_for(
            txn,
            &dormant_naming_context(interface, host_machine_id),
        )
        .await?;
        if dormant_naming_is_stale(interface, &hostname) {
            return Ok(true);
        }
    }

    if let Some((primary, segment)) = primary {
        let active_addresses = addresses_of(primary);
        let active_hostname = host_naming::preview_hostname_for(
            txn,
            &active_naming_context(primary, &active_addresses, host_machine_id),
        )
        .await?;
        if primary_naming_is_stale(primary, segment, &active_hostname) {
            return Ok(true);
        }
    }

    Ok(false)
}

/// The locked pass of `reconcile_admin_addresses_for_host`: takes the admin
/// segment advisory locks and the host's row locks, re-reads the host's admin
/// interfaces, re-checks the unlocked predicate on that read, and repairs what
/// is left.
async fn repair_admin_addresses_for_host(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<AdminReconcile> {
    let mut txn = Transaction::begin_inner(txn).await?;

    // Lock all admin segments up front instead of doing a precise pre-read of
    // this host's segment set. The precise approach would need a locked re-read
    // and retry if the host's admin interfaces moved between segments; admin
    // segment count is expected to be small, so the broader lock keeps the
    // ordering obvious and deadlock-safe.
    //
    // This matches allocator lock ordering: segment advisory lock first, then
    // machine interface/address row locks. The mode is the allocators' too:
    // the writes below are protected by the row locks and by the allocator's
    // per-IP locks, so the pass needs ordering against other allocators, not
    // exclusion from them.
    let segments = load_and_lock_all_admin_segments(txn.as_pgconn()).await?;
    let segments_by_id = segments_by_id(&segments);

    // Lock the interface rows, then their address rows. After a wait on a row
    // another repair held, the locking read returns the interface tuples
    // refreshed but the joined address rows from its pre-wait snapshot, so
    // the rows are read again below once every lock is held.
    let interface_ids = find_host_admin_interfaces_for_update(txn.as_pgconn(), host_machine_id)
        .await?
        .into_iter()
        .map(|interface| interface.id)
        .collect::<Vec<_>>();
    lock_admin_interface_addresses(txn.as_pgconn(), &interface_ids).await?;

    // Start from all host admin interfaces so a non-DPU primary admin NIC can remain the active
    // config source while DPU-backed links are treated as dormant.
    let mut interfaces = find_host_admin_interfaces(txn.as_pgconn(), host_machine_id).await?;
    if interfaces.is_empty() {
        txn.commit().await?;
        return Ok(AdminReconcile::NoAdminInterfaces);
    }
    if !has_dpu_backed_host_link(&interfaces)
        || !admin_addresses_need_repair(
            txn.as_pgconn(),
            host_machine_id,
            &segments_by_id,
            &interfaces,
        )
        .await?
    {
        txn.commit().await?;
        return Ok(AdminReconcile::Done {
            active_config_changed: false,
        });
    }

    let primary_to_repair = match primary_admin_interface(
        txn.as_pgconn(),
        host_machine_id,
        &segments_by_id,
        &interfaces,
    )
    .await?
    {
        PrimaryAdminInterface::DpuBacked { index, segment } => Some((index, segment)),
        PrimaryAdminInterface::NotDpuBacked => None,
        PrimaryAdminInterface::Broken(error) => return Err(error),
    };

    let mut active_config_changed = false;

    if let Some((primary_index, primary_segment)) = primary_to_repair {
        // Repair the active interface first. If a dormant DPU-backed interface already owns a
        // same-segment DHCP address, move it so the host keeps its current admin IP across
        // primary-DPU changes. If there is no reusable address, allocate only the missing family.
        let missing_families =
            families_missing_on_primary(&interfaces[primary_index], primary_segment)
                .collect::<Vec<_>>();
        for family in missing_families {
            if let Some((donor_index, donor_address)) =
                find_reusable_dhcp_address(&interfaces, primary_index, family)
            {
                // Preserve the host-visible admin IP when primary-DPU ownership
                // changes. See the function-level DHCP path invariant above.
                move_dhcp_address_to_interface(
                    txn.as_pgconn(),
                    interfaces[primary_index].id,
                    interfaces[donor_index].id,
                    donor_address.address,
                )
                .await?;

                // Keep the local snapshot aligned with the database mutations:
                // The database row has moved, but `interfaces` is the source of truth for the rest of
                // this reconciliation pass. Update it immediately so dormant cleanup does not think the
                // donor still owns this DHCP address, and so primary hostname selection uses the address
                // that will actually be visible through DHCP and DNS after commit.
                interfaces[donor_index].addresses.retain(|address| {
                    !(address.address == donor_address.address && address.movable_dhcp)
                });
                interfaces[primary_index].addresses.push(donor_address);
                active_config_changed = true;
            } else {
                // Existing addresses and donor transfers remain valid on Reserved segments;
                // only a new pool allocation requires Dynamic allocation policy.
                check_dpu_host_link_allocation(
                    txn.as_pgconn(),
                    interfaces[primary_index].mac_address,
                    &[family],
                    Some(interfaces[primary_index].id),
                )
                .await?;
                validate_dynamic_allocation(
                    primary_segment,
                    interfaces[primary_index].mac_address,
                )?;
                let allocated = allocate_address_for_family(
                    txn.as_pgconn(),
                    interfaces[primary_index].id,
                    primary_segment,
                    family,
                    AllocationType::Dhcp,
                )
                .await?;
                interfaces[primary_index]
                    .addresses
                    .extend(allocated.into_iter().map(|address| AdminLinkAddress {
                        address,
                        movable_dhcp: true,
                    }));
                // The allocation also re-derives the hostname; refresh our local
                // copy so the final naming pass below sees the row's real name.
                interfaces[primary_index].hostname =
                    find_one(txn.as_pgconn(), interfaces[primary_index].id)
                        .await?
                        .hostname;
                active_config_changed = true;
            }
        }
    }

    // Remove DHCP allocations from dormant interfaces and make addressless
    // rows DNS-silent with deterministic MAC-derived hostnames. This cleanup is intentionally not
    // reported as an active config change by itself.
    for interface in interfaces
        .iter_mut()
        .filter(|interface| is_dormant_link(interface))
    {
        let deleted = delete_dhcp_addresses_from_interface(txn.as_pgconn(), interface.id).await?;
        if !deleted.is_empty() {
            interface.addresses.retain(|address| !address.movable_dhcp);
        }

        if interface.addresses.is_empty() {
            // This interface has lost all its IP addresses. The IP style parks
            // it under a placeholder name; fun keeps the name it already has;
            // serial renames it to its `serial-<mac>` form once the machine's
            // serial is known. Either way we clear its domain so it drops out
            // of DNS, since with no address there's nothing for a name to
            // point at.
            let hostname = host_naming::hostname_for(
                txn.as_pgconn(),
                &dormant_naming_context(interface, host_machine_id),
            )
            .await?;
            if dormant_naming_is_stale(interface, &hostname) {
                update_hostname_and_domain(txn.as_pgconn(), interface.id, &hostname, None).await?;
                interface.hostname = hostname;
                interface.domain_id = None;
            }
        }
    }

    if let Some((primary_index, primary_segment)) = primary_to_repair {
        // Finally, make the primary DPU-backed interface metadata match the address that
        // will be visible through DHCP, DNS, and DPU admin config.
        let primary = &interfaces[primary_index];
        if primary.addresses.is_empty() {
            return Err(DatabaseError::internal(format!(
                "Primary admin interface {} has no address after reconciliation",
                primary.id
            )));
        }
        let active_addresses = addresses_of(primary);
        let active_hostname = host_naming::hostname_for(
            txn.as_pgconn(),
            &active_naming_context(primary, &active_addresses, host_machine_id),
        )
        .await?;
        if primary_naming_is_stale(primary, primary_segment, &active_hostname) {
            update_hostname_and_domain(
                txn.as_pgconn(),
                primary.id,
                &active_hostname,
                primary_segment.config.subdomain_id,
            )
            .await?;
            active_config_changed = true;
        }
    }

    txn.commit().await?;
    Ok(AdminReconcile::Done {
        active_config_changed,
    })
}

/// Naming input for a dormant DPU-backed link that has lost every address.
fn dormant_naming_context<'a>(
    interface: &'a AdminInterfaceForReconcile,
    host_machine_id: &MachineId,
) -> NamingContext<'a> {
    NamingContext {
        mac_address: interface.mac_address,
        addresses: &[],
        current_hostname: Some(&interface.hostname),
        machine_id: Some(*host_machine_id),
        // Always false for a dormant link, but read from the row so the
        // context stays accurate if a caller's filter changes. A non-primary
        // never takes the machine's (shared) bare serial.
        is_primary: interface.primary_interface,
        // DPU-backed host links are data interfaces by definition.
        interface_type: InterfaceType::Data,
        interface_id: Some(interface.id),
        domain_id: interface.domain_id,
    }
}

/// Naming input for the active primary DPU-backed link and the addresses it
/// will publish.
fn active_naming_context<'a>(
    primary: &'a AdminInterfaceForReconcile,
    active_addresses: &'a [IpAddr],
    host_machine_id: &MachineId,
) -> NamingContext<'a> {
    NamingContext {
        mac_address: primary.mac_address,
        addresses: active_addresses,
        current_hostname: Some(&primary.hostname),
        // The primary admin interface: where serial naming takes effect, once the
        // machine's discovered serial is available.
        machine_id: Some(*host_machine_id),
        is_primary: true,
        // The primary admin interface is a data interface by definition.
        interface_type: InterfaceType::Data,
        interface_id: Some(primary.id),
        domain_id: primary.domain_id,
    }
}

/// The primary admin interface of a host, as both reconcile passes classify it.
enum PrimaryAdminInterface<'a> {
    /// The primary is a DPU-backed link: the interface the locked pass repairs,
    /// with the segment it allocates from.
    DpuBacked {
        index: usize,
        segment: &'a NetworkSegment,
    },
    /// The host boots from a non-DPU NIC, in the admin set or outside it (a
    /// HostInband integrated NIC on a managed-DPU host). Valid: every DPU
    /// admin link is dormant and only gets cleaned up.
    NotDpuBacked,
    /// The locked pass fails on this host with the carried error: its primary
    /// segment is not an admin segment, or it has no primary interface at all.
    Broken(DatabaseError),
}

async fn primary_admin_interface<'a>(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
    segments_by_id: &HashMap<NetworkSegmentId, &'a NetworkSegment>,
    interfaces: &[AdminInterfaceForReconcile],
) -> DatabaseResult<PrimaryAdminInterface<'a>> {
    let Some(index) = interfaces
        .iter()
        .position(|interface| interface.primary_interface)
    else {
        return Ok(
            if machine_has_primary_interface(host_machine_id, txn).await? {
                PrimaryAdminInterface::NotDpuBacked
            } else {
                PrimaryAdminInterface::Broken(DatabaseError::internal(format!(
                    "Host {host_machine_id} has DPU-backed admin interfaces but no primary admin interface"
                )))
            },
        );
    };
    if !interfaces[index].is_dpu_backed_host_link {
        return Ok(PrimaryAdminInterface::NotDpuBacked);
    }
    Ok(match segments_by_id.get(&interfaces[index].segment_id) {
        Some(segment) => PrimaryAdminInterface::DpuBacked { index, segment },
        None => PrimaryAdminInterface::Broken(DatabaseError::internal(format!(
            "Primary admin segment {} was not loaded for host {host_machine_id}",
            interfaces[index].segment_id
        ))),
    })
}

fn has_dpu_backed_host_link(interfaces: &[AdminInterfaceForReconcile]) -> bool {
    interfaces
        .iter()
        .any(|interface| interface.is_dpu_backed_host_link)
}

/// A DPU-backed host link that is not the host's primary interface.
fn is_dormant_link(interface: &AdminInterfaceForReconcile) -> bool {
    interface.is_dpu_backed_host_link && !interface.primary_interface
}

fn dormant_links(
    interfaces: &[AdminInterfaceForReconcile],
) -> impl Iterator<Item = &AdminInterfaceForReconcile> {
    interfaces
        .iter()
        .filter(|interface| is_dormant_link(interface))
}

fn has_dhcp_address(interface: &AdminInterfaceForReconcile) -> bool {
    interface
        .addresses
        .iter()
        .any(|address| address.movable_dhcp)
}

fn addresses_of(interface: &AdminInterfaceForReconcile) -> Vec<IpAddr> {
    interface
        .addresses
        .iter()
        .map(|address| address.address)
        .collect()
}

/// Address families `segment` serves that `primary` holds no address for.
fn families_missing_on_primary<'a>(
    primary: &'a AdminInterfaceForReconcile,
    segment: &'a NetworkSegment,
) -> impl Iterator<Item = IpAddressFamily> + 'a {
    [IpAddressFamily::Ipv4, IpAddressFamily::Ipv6]
        .into_iter()
        .filter(move |family| {
            segment
                .prefixes
                .iter()
                .any(|prefix| prefix.prefix.is_address_family(*family))
        })
        .filter(move |family| {
            !primary
                .addresses
                .iter()
                .any(|address| address.address.is_address_family(*family))
        })
}

/// An addressless dormant link must carry no domain and its derived name.
fn dormant_naming_is_stale(interface: &AdminInterfaceForReconcile, hostname: &str) -> bool {
    interface.domain_id.is_some() || interface.hostname != hostname
}

/// The primary must carry its derived name and its segment's subdomain.
fn primary_naming_is_stale(
    primary: &AdminInterfaceForReconcile,
    segment: &NetworkSegment,
    active_hostname: &str,
) -> bool {
    primary.hostname != active_hostname || primary.domain_id != segment.config.subdomain_id
}

const HOST_ADMIN_INTERFACES_QUERY: &str = concatcp!(
    r#"
SELECT
    mi.id,
    mi.segment_id,
    mi.hostname,
    mi.domain_id,
    mi.primary_interface,
    "#,
    DPU_SERVED_HOST_LINK,
    r#" AS is_dpu_backed_host_link,
    mi.mac_address,
    mia.address,
    mia.address IS NOT NULL AND mia.allocation_type = 'dhcp'
        AND mia.reserved_by_mac IS NULL AS movable_dhcp
FROM machine_interfaces mi
JOIN network_segments ns ON ns.id = mi.segment_id
LEFT JOIN machine_interface_addresses mia ON mia.interface_id = mi.id
WHERE mi.machine_id = $1
  AND ns.network_segment_type = 'admin'
ORDER BY mi.id, mia.address"#
);

/// Finds host-owned admin interfaces without locking them.
async fn find_host_admin_interfaces(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<Vec<AdminInterfaceForReconcile>> {
    load_host_admin_interfaces(txn, host_machine_id, HOST_ADMIN_INTERFACES_QUERY).await
}

/// Finds host-owned admin interfaces and locks the interface rows.
async fn find_host_admin_interfaces_for_update(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
) -> DatabaseResult<Vec<AdminInterfaceForReconcile>> {
    load_host_admin_interfaces(
        txn,
        host_machine_id,
        concatcp!(HOST_ADMIN_INTERFACES_QUERY, "\nFOR UPDATE OF mi"),
    )
    .await
}

async fn load_host_admin_interfaces(
    txn: &mut PgConnection,
    host_machine_id: &MachineId,
    query: &'static str,
) -> DatabaseResult<Vec<AdminInterfaceForReconcile>> {
    let rows: Vec<AdminInterfaceForReconcileRow> = sqlx::query_as(query)
        .bind(host_machine_id)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    let mut interfaces: Vec<AdminInterfaceForReconcile> = Vec::new();
    for row in rows {
        let need_new_interface = match interfaces.last() {
            Some(interface) => interface.id != row.id,
            None => true,
        };
        if need_new_interface {
            interfaces.push(AdminInterfaceForReconcile {
                id: row.id,
                segment_id: row.segment_id,
                hostname: row.hostname,
                domain_id: row.domain_id,
                primary_interface: row.primary_interface,
                is_dpu_backed_host_link: row.is_dpu_backed_host_link,
                mac_address: row.mac_address,
                addresses: Vec::new(),
            });
        }

        if let Some(address) = row.address {
            interfaces
                .last_mut()
                .expect("interface was just pushed or already exists")
                .addresses
                .push(AdminLinkAddress {
                    address,
                    movable_dhcp: row.movable_dhcp,
                });
        }
    }

    Ok(interfaces)
}

/// Locks existing address rows for the interfaces that reconciliation may mutate.
async fn lock_admin_interface_addresses(
    txn: &mut PgConnection,
    interface_ids: &[MachineInterfaceId],
) -> DatabaseResult<()> {
    if interface_ids.is_empty() {
        return Ok(());
    }

    let ids = interface_ids
        .iter()
        .copied()
        .map(uuid::Uuid::from)
        .collect::<Vec<_>>();
    let query = r#"
SELECT id
FROM machine_interface_addresses
WHERE interface_id = ANY($1::uuid[])
ORDER BY interface_id, address
FOR UPDATE"#;

    sqlx::query(query)
        .bind(ids)
        .fetch_all(txn)
        .await
        .map(|_| ())
        .map_err(|e| DatabaseError::query(query, e))
}

/// Loads every admin segment, sorted by id, without locking.
async fn load_admin_segments(txn: &mut PgConnection) -> DatabaseResult<Vec<NetworkSegment>> {
    let mut segment_ids =
        db_network_segment::list_segment_ids(&mut *txn, Some(NetworkSegmentType::Admin)).await?;
    segment_ids.sort();
    segment_ids.dedup();

    if segment_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut segments = db_network_segment::find_by(
        &mut *txn,
        ObjectColumnFilter::List(db_network_segment::IdColumn, &segment_ids),
        Default::default(),
    )
    .await?;
    segments.sort_by_key(|segment| segment.id);

    if segments.len() != segment_ids.len() {
        return Err(DatabaseError::internal(format!(
            "Loaded {} admin segments for {} admin segment IDs",
            segments.len(),
            segment_ids.len(),
        )));
    }

    Ok(segments)
}

/// Loads every admin segment and locks them all, ascending, in the mode the
/// admin allocators use (see `segment_lock_mode`), before the caller takes
/// row locks.
///
/// This intentionally locks more broadly than the specific host touches so reconciliation follows
/// the same high-level lock order as address allocation: segment advisory lock first, then
/// machine interface/address row locks.
async fn load_and_lock_all_admin_segments(
    txn: &mut PgConnection,
) -> DatabaseResult<Vec<NetworkSegment>> {
    let segments = load_admin_segments(txn).await?;
    let segment_ids = segments
        .iter()
        .map(|segment| segment.id)
        .collect::<Vec<_>>();
    // One mode for the whole set: a single IPv6 admin prefix makes every
    // admin segment exclusive, so an IPv6 allocation on that segment later in
    // the transaction re-acquires a held key instead of upgrading one.
    match segment_lock_mode(
        segments
            .iter()
            .flat_map(|segment| &segment.prefixes)
            .map(|prefix| &prefix.prefix),
    ) {
        SegmentLockMode::Shared => lock_network_segments_shared(txn, &segment_ids).await?,
        SegmentLockMode::Exclusive => lock_network_segments_exclusive(txn, &segment_ids).await?,
    }
    Ok(segments)
}

fn segments_by_id(segments: &[NetworkSegment]) -> HashMap<NetworkSegmentId, &NetworkSegment> {
    segments
        .iter()
        .map(|segment| (segment.id, segment))
        .collect()
}

/// Finds an existing same-segment DHCP address that can be reused by the primary interface.
fn find_reusable_dhcp_address(
    interfaces: &[AdminInterfaceForReconcile],
    primary_index: usize,
    family: IpAddressFamily,
) -> Option<(usize, AdminLinkAddress)> {
    let primary_segment_id = interfaces[primary_index].segment_id;
    interfaces
        .iter()
        .enumerate()
        .filter(|(index, interface)| {
            *index != primary_index
                && interface.is_dpu_backed_host_link
                && interface.segment_id == primary_segment_id
        })
        .find_map(|(index, interface)| {
            interface
                .addresses
                .iter()
                .find(|address| address.movable_dhcp && address.address.is_address_family(family))
                .copied()
                .map(|address| (index, address))
        })
}

/// Moves a DHCP address between two DPU-backed host interfaces on the same admin segment.
///
/// This intentionally changes the MAC associated with the persisted DHCP allocation. That is only
/// correct for the DPU-side `forge-dhcp-server` admin path, where the generated active host config
/// is authoritative. A Kea-backed path would also need external lease/cache synchronization.
async fn move_dhcp_address_to_interface(
    txn: &mut PgConnection,
    destination_interface_id: MachineInterfaceId,
    source_interface_id: MachineInterfaceId,
    address: IpAddr,
) -> DatabaseResult<()> {
    let query = r#"
UPDATE machine_interface_addresses AS mia
SET interface_id = $1
FROM machine_interfaces source_interface, machine_interfaces destination_interface
WHERE mia.interface_id = $2
  AND mia.address = $3::inet
  AND mia.allocation_type = $4
  AND mia.reserved_by_mac IS NULL
  AND source_interface.id = $2
  AND destination_interface.id = $1
  AND source_interface.segment_id = destination_interface.segment_id
RETURNING mia.address"#;

    let moved: Option<IpAddr> = sqlx::query_scalar(query)
        .bind(destination_interface_id)
        .bind(source_interface_id)
        .bind(address)
        .bind(AllocationType::Dhcp)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    match moved {
        Some(_) => {
            // The address now answers under the destination's name; both
            // interfaces are on one segment but may publish into different zones.
            crate::dns::domain::bump_serial_for_interfaces(
                txn,
                &[source_interface_id, destination_interface_id],
            )
            .await?;
            record_allocation_removal(txn, source_interface_id, address.address_family()).await
        }
        None => Err(DatabaseError::internal(format!(
            "Could not move DHCP address {address} from interface {source_interface_id} to {destination_interface_id}",
        ))),
    }
}

/// Deletes unmarked DHCP addresses from a dormant link and returns the deleted addresses.
async fn delete_dhcp_addresses_from_interface(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> DatabaseResult<Vec<IpAddr>> {
    let query = "DELETE FROM machine_interface_addresses
        WHERE interface_id = $1 AND allocation_type = $2 AND reserved_by_mac IS NULL
        RETURNING address";
    let removed: Vec<IpAddr> = sqlx::query_scalar(query)
        .bind(interface_id)
        .bind(AllocationType::Dhcp)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if !removed.is_empty() {
        crate::dns::domain::bump_serial_for_interface(txn, interface_id).await?;
    }
    for address in &removed {
        record_allocation_removal(txn, interface_id, address.address_family()).await?;
    }
    Ok(removed)
}

/// Validates a new Domain reference under the interface row lock.
/// Retained references may already point at a deleted Domain. Address cleanup
/// can preserve or clear those references; only adding or rebinding needs a live
/// target. Read the current reference after locking so a concurrent rebind
/// cannot make the same-ID exception apply to a stale snapshot.
async fn validate_domain_reference_update(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    domain_id: Option<DomainId>,
) -> DatabaseResult<()> {
    let Some(domain_id) = domain_id else {
        return Ok(());
    };
    let query = "SELECT domain_id FROM machine_interfaces WHERE id = $1 FOR UPDATE";
    let current_domain: Option<Option<DomainId>> = sqlx::query_scalar(query)
        .bind(interface_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if current_domain.is_some_and(|current| current != Some(domain_id)) {
        crate::dns::domain::lock_live_for_reference(txn, domain_id).await?;
    }
    Ok(())
}

/// Updates hostname and domain together for a machine interface.
async fn update_hostname_and_domain(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    hostname: &str,
    domain_id: Option<DomainId>,
) -> DatabaseResult<bool> {
    validate_domain_reference_update(txn, interface_id, domain_id).await?;

    // The old zone loses the name and the new zone gains it, so both serials
    // advance when the row actually changed. The sub-select in RETURNING runs
    // under the statement's snapshot, which cannot see the row this same
    // statement modified, so it yields the domain_id from before the update.
    let query = r#"
UPDATE machine_interfaces
SET hostname = $1, domain_id = $2
WHERE id = $3
  AND (hostname IS DISTINCT FROM $1 OR domain_id IS DISTINCT FROM $2)
RETURNING (SELECT domain_id FROM machine_interfaces WHERE id = $3)"#;
    let previous_domain: Option<Option<DomainId>> = sqlx::query_scalar(query)
        .bind(hostname)
        .bind(domain_id)
        .bind(interface_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let Some(previous_domain) = previous_domain else {
        return Ok(false);
    };
    let changed_zones: Vec<DomainId> = previous_domain
        .into_iter()
        .chain(domain_id)
        .unique()
        .collect();
    crate::dns::domain::bump_serial(txn, &changed_zones).await?;

    Ok(true)
}

/// Syncs a machine interface's hostname to its current address state after an
/// address deletion, deferring to the configured naming strategy (the IP style
/// re-derives from the remaining addresses or parks the interface under the
/// dormant `noip-{mac}` placeholder; the other styles keep their names). When
/// no addresses remain the domain is cleared so the interface drops out of DNS.
pub async fn sync_hostname_after_address_change(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
) -> DatabaseResult<()> {
    let mut snapshot = find_one(&mut *txn, interface_id).await?;
    // The snapshot aggregates addresses in no particular order; sort them so
    // the derived name is stable across events.
    snapshot.addresses.sort();
    // With no addresses left, clear the domain so this interface drops out of
    // DNS (a name needs an address to point at); otherwise keep its domain.
    let domain_id = if snapshot.addresses.is_empty() {
        None
    } else {
        snapshot.domain_id
    };
    let hostname =
        host_naming::hostname_for(&mut *txn, &NamingContext::from_snapshot(&snapshot)).await?;
    update_hostname_and_domain(txn, interface_id, &hostname, domain_id).await?;
    Ok(())
}

/// Syncs hostname/domain after an address assignment.
///
/// Address-bearing interfaces rejoin the owning segment's domain so DHCP/DNS
/// projections can find them; addressless interfaces remain DNS-silent.
pub async fn sync_hostname_after_address_assignment(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    domain_id: Option<DomainId>,
) -> DatabaseResult<()> {
    // Read fresh address state before deriving the hostname and DNS domain.
    let mut snapshot = find_one(&mut *txn, interface_id).await?;
    snapshot.addresses.sort();
    let domain_id = if snapshot.addresses.is_empty() {
        None
    } else {
        domain_id
    };

    // Derive the hostname under the target domain and write both together.
    let ctx = NamingContext {
        domain_id,
        ..NamingContext::from_snapshot(&snapshot)
    };
    let hostname = host_naming::hostname_for(&mut *txn, &ctx).await?;
    update_hostname_and_domain(txn, interface_id, &hostname, domain_id).await?;
    Ok(())
}

pub async fn find_by_machine_and_segment(
    conn: impl DbReader<'_>,
    machine_id: &MachineId,
    segment_id: NetworkSegmentId,
) -> Result<Vec<MachineInterfaceSnapshot>, DatabaseError> {
    static QUERY: &str = concat!(
        machine_interface_snapshot_query!(),
        " WHERE mi.machine_id = $1 AND mi.segment_id = $2::uuid",
    );
    sqlx::query_as::<_, MachineInterfaceSnapshot>(QUERY)
        .bind(machine_id)
        .bind(segment_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
        .map(|interfaces| interfaces.into_iter().collect())
}

/// Update the segment_id and domain_id for a machine interface. Used
/// when a static address assignment or DHCP re-discovery places an
/// interface on a different segment than it was previously on.
pub async fn update_segment_id(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    segment_id: NetworkSegmentId,
    domain_id: Option<DomainId>,
) -> DatabaseResult<()> {
    validate_domain_reference_update(txn, interface_id, domain_id).await?;

    // The interface's names leave the old zone and appear in the new one, so
    // both serials advance when the row actually changed. The sub-select in
    // RETURNING sees the pre-update row, so it yields the old domain_id; see
    // `update_hostname_and_domain`.
    let query = "UPDATE machine_interfaces SET segment_id = $1, domain_id = $2
                 WHERE id = $3
                   AND (segment_id IS DISTINCT FROM $1 OR domain_id IS DISTINCT FROM $2)
                 RETURNING (SELECT domain_id FROM machine_interfaces WHERE id = $3)";
    let previous_domain: Option<Option<DomainId>> = sqlx::query_scalar(query)
        .bind(segment_id)
        .bind(domain_id)
        .bind(interface_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let Some(previous_domain) = previous_domain else {
        return Ok(());
    };
    let changed_zones: Vec<DomainId> = previous_domain
        .into_iter()
        .chain(domain_id)
        .unique()
        .collect();
    crate::dns::domain::bump_serial(txn, &changed_zones).await
}

/// A DHCPv6 information request can leave a row with no address on the
/// relay's segment. Only such an unowned observation may follow a park:
/// removing an address from an initialized interface does not make it new.
/// The caller holds the interface lock and has checked the requested family.
async fn parked_address_for_observation(
    txn: &mut PgConnection,
    interface: &MachineInterfaceSnapshot,
    family: IpAddressFamily,
) -> DatabaseResult<Option<IpAddr>> {
    if !interface.addresses.is_empty()
        || interface.last_dhcp.is_none()
        || !interface_is_unassociated(interface)
        || !interface
            .network_segment_type
            .is_some_and(NetworkSegmentType::uses_machine_interface_addresses)
    {
        return Ok(None);
    }
    let sibling = match family {
        IpAddressFamily::Ipv4 => IpAddressFamily::Ipv6,
        IpAddressFamily::Ipv6 => IpAddressFamily::Ipv4,
    };
    if !can_apply_expected_allocation(&mut *txn, interface.id, sibling).await? {
        return Ok(None);
    }
    machine_interface_address::lock_parked_address(txn, interface.mac_address, family).await
}

/// Resolve authoritative DHCP candidates before reconciling existing interface
/// ownership. Only a stateful caller holding the source segment and interface
/// locks can supply `locked_initial_allocation` and relocate an observation.
async fn reconcile_interface_segment(
    txn: &mut PgConnection,
    existing_interface: &mut MachineInterfaceSnapshot,
    relays: &[IpAddr],
    expected_interface: Option<&ExpectedInterface>,
    locked_initial_allocation: Option<(IpAddressFamily, &[NetworkSegmentId])>,
) -> DatabaseResult<()> {
    // An explicit typed declaration guards an existing row. Legacy `nic_type`
    // only narrowed initial DHCP selection, so it must not invalidate a row
    // that earlier versions already placed on a different segment type.
    let mut relay_segments = if expected_interface
        .and_then(ExpectedInterface::segment_type_guard)
        .is_some()
    {
        network_segments_for_dhcp_relays(&mut *txn, relays, expected_interface).await?
    } else {
        db_network_segment::for_relay_all(&mut *txn, relays).await?
    };

    if relay_segments.is_empty() {
        return Err(DatabaseError::FailedPrecondition(format!(
            "No network segment defined for DHCP relay addresses: {}",
            relays.iter().join(", ")
        )));
    };
    let exact_segment_ids = exact_dhcpv6_link_address_segment_ids(&relay_segments, relays);
    // Prefix fallback candidates remain useful for allocation fallback, but an
    // exact DHCPv6 link-address is authoritative for existing-MAC ownership.
    if !exact_segment_ids.is_empty() {
        relay_segments.retain(|segment| exact_segment_ids.contains(&segment.id));
    }
    let preserved = expected_interface.and_then(|interface| interface.ip_allocation)
        == Some(ExpectedInterfaceIpAllocation::Preserved);
    if preserved
        && let Some((family, locked_ids)) = locked_initial_allocation
        && !relay_segments
            .iter()
            .any(|s| s.id == existing_interface.segment_id)
        && let Some(parked) =
            parked_address_for_observation(txn, existing_interface, family).await?
    {
        let candidates = select_dhcp_relay_segments(relay_segments, relays, expected_interface)?;
        let segment = locked_restore_segment(parked, &candidates, locked_ids)?;
        update_segment_id(
            txn,
            existing_interface.id,
            segment.id,
            segment.config.subdomain_id,
        )
        .await?;
        *existing_interface = find_one(&mut *txn, existing_interface.id).await?;
        return Ok(());
    }
    // Keep the existing mismatch status for ordinary renewals. A reservation
    // incompatible with the selected segment is an operator precondition.
    let mismatch: fn(String) -> DatabaseError = if preserved {
        DatabaseError::FailedPrecondition
    } else {
        DatabaseError::internal
    };
    reconcile_interface_segment_candidates(txn, existing_interface, &relay_segments, mismatch).await
}

/// Preserve existing candidate ownership and addressed static assignments; reject other segments.
///
/// An addressless static interface may move to a single candidate. Lock and reread it first
/// so a concurrent static assignment cannot be moved with a stale snapshot. Callers must keep
/// the transaction open through the update and acquire any allocation segment locks first.
async fn reconcile_interface_segment_candidates(
    txn: &mut PgConnection,
    existing_interface: &mut MachineInterfaceSnapshot,
    segments: &[NetworkSegment],
    mismatch: fn(String) -> DatabaseError,
) -> DatabaseResult<()> {
    let authoritative_segment_ids = segments
        .iter()
        .map(|segment| segment.id)
        .collect::<Vec<_>>();
    if authoritative_segment_ids.contains(&existing_interface.segment_id) {
        return Ok(());
    }

    let static_segment_id = match crate::network_segment::static_assignments(&mut *txn).await {
        Ok(segment) => Some(segment.id),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };

    if Some(existing_interface.segment_id) == static_segment_id
        && existing_interface.addresses.is_empty()
    {
        // Static assignment locks the interface before inserting an address.
        // Wait for that writer, then refresh both the segment and addresses so
        // an old addressless snapshot cannot move its new static allocation.
        lock_for_address_assignment(txn, existing_interface.id).await?;
        *existing_interface = find_one(&mut *txn, existing_interface.id).await?;
        if authoritative_segment_ids.contains(&existing_interface.segment_id) {
            return Ok(());
        }
    }
    let on_static_assignments = Some(existing_interface.segment_id) == static_segment_id;

    // If the interface is on static-assignments with no addresses (as in
    // the static address was removed), move it to the discovered segment
    // so it can get a DHCP-allocated IP.
    if on_static_assignments && existing_interface.addresses.is_empty() {
        let [segment] = segments else {
            return Err(mismatch(format!(
                "cannot move interface from static-assignments with multiple candidate segments: {}",
                describe_segment_candidates(segments),
            )));
        };

        tracing::info!(
            mac_address = %existing_interface.mac_address,
            previous_network_segment_id = %existing_interface.segment_id,
            next_network_segment_id = %segment.id,
            "Moving interface from static-assignments into DHCP-managed segment"
        );
        update_segment_id(
            txn,
            existing_interface.id,
            segment.id,
            segment.config.subdomain_id,
        )
        .await?;
        existing_interface.segment_id = segment.id;
    } else if on_static_assignments {
        // ...and if the interface is on static-assignments and still has
        // an addresse, the static assignment takes priority, so we leave
        // it as-is.
        tracing::debug!(
            mac_address = %existing_interface.mac_address,
            "Interface on static-assignments with addresses, leaving as-is"
        );
    } else {
        // And if it's a different managed segment, then yell. This logic
        // existing before the static-assigmnents and DHCP "reservation"
        // integration.
        return Err(mismatch(format!(
            "Network segment mismatch for existing MAC address: {} stored segment: {} discovery candidates: {}",
            existing_interface.mac_address,
            existing_interface.segment_id,
            describe_segment_candidates(segments),
        )));
    }

    Ok(())
}

/// Allocate pool addresses of `allocation_type` for one missing family.
///
/// Other families and the caller's prior writes are unchanged. The interface must
/// still belong to `segment` after locking, or this returns `FailedPrecondition`.
/// Successful assignment updates its hostname and domain; no matching prefix
/// returns an empty vector without those updates.
///
/// Ownership races retry within savepoints up to `HOST_ALLOCATION_MAX_ATTEMPTS`,
/// then return `Internal`. Prefix exhaustion returns `ResourceExhausted`; candidate
/// lock contention returns `TryAgain` at the end of the prefix or scan budget.
pub async fn allocate_address_for_family(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    segment: &NetworkSegment,
    family: carbide_network::ip::IpAddressFamily,
    allocation_type: AllocationType,
) -> DatabaseResult<Vec<IpAddr>> {
    for _ in 0..HOST_ALLOCATION_MAX_ATTEMPTS {
        let mut allocation_txn = Transaction::begin_inner(txn).await?;
        match try_allocate_address_for_family(
            &mut allocation_txn,
            interface_id,
            segment,
            family,
            allocation_type,
        )
        .await
        {
            Ok(addresses) => {
                allocation_txn.commit().await?;
                // With no prefix for this family, leave the hostname and
                // domain exactly as they were.
                if !addresses.is_empty() {
                    sync_hostname_after_address_assignment(
                        txn,
                        interface_id,
                        segment.config.subdomain_id,
                    )
                    .await?;
                }
                return Ok(addresses);
            }
            Err(DatabaseError::AddressAlreadyInUse(_)) => {
                // A writer can claim the address after selection. Release this
                // attempt's locks and writes before selecting another address.
                allocation_txn.rollback().await?;
            }
            Err(error) => {
                allocation_txn.rollback().await?;
                return Err(error);
            }
        }
    }

    Err(DatabaseError::internal(format!(
        "unable to allocate {family:?} addresses for interface {interface_id} within {HOST_ALLOCATION_MAX_ATTEMPTS} attempts"
    )))
}

async fn try_allocate_address_for_family(
    allocation_txn: &mut crate::Transaction<'_>,
    interface_id: MachineInterfaceId,
    segment: &NetworkSegment,
    family: IpAddressFamily,
    allocation_type: AllocationType,
) -> DatabaseResult<Vec<IpAddr>> {
    if family == IpAddressFamily::Ipv6 {
        lock_network_segment_exclusive(allocation_txn, segment).await?;
    } else {
        lock_network_segments_shared(allocation_txn, std::slice::from_ref(&segment.id)).await?;
    }
    let current_segment_id =
        lock_for_address_assignment(allocation_txn.as_mut(), interface_id).await?;
    if current_segment_id != segment.id {
        return Err(DatabaseError::FailedPrecondition(format!(
            "interface {interface_id} belongs to segment {}, not allocation segment {}",
            current_segment_id, segment.id,
        )));
    }

    let mut allocated_addresses = Vec::new();
    for prefix in segment
        .prefixes
        .iter()
        .filter(|prefix| prefix.prefix.is_address_family(family))
    {
        let address = allocate_next_ip_with_retry(allocation_txn, segment, prefix).await?;
        crate::machine_interface_address::insert(
            allocation_txn.as_mut(),
            interface_id,
            address,
            allocation_type,
        )
        .await?;
        allocated_addresses.push(address);
    }

    Ok(allocated_addresses)
}

/// Record that this interface just DHCPed, so it must still exist
pub async fn update_last_dhcp(
    txn: &mut PgConnection,
    interface_id: MachineInterfaceId,
    timestamp: Option<DateTime<Utc>>,
) -> Result<(), DatabaseError> {
    let query_timestamp = match timestamp {
        Some(t) => t,
        None => Utc::now(),
    };
    let query = "UPDATE machine_interfaces SET last_dhcp = $1::TIMESTAMPTZ WHERE id=$2::uuid";
    sqlx::query(query)
        .bind(query_timestamp.to_rfc3339())
        .bind(interface_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Delete an interface.
///
/// When `release_reserved_addresses` is `false` (the default teardown for
/// `DeleteInterface` and non-wipe force deletion), any address the interface
/// marked for preservation is parked as a reservation owned by its MAC so the
/// same MAC can reclaim it on re-ingestion. Set it to `true` for an intentional
/// permanent wipe, which deletes those addresses too.
pub async fn delete(
    interface_id: &MachineInterfaceId,
    txn: &mut PgConnection,
    release_reserved_addresses: bool,
) -> Result<(), DatabaseError> {
    let query =
        "DELETE FROM machine_interfaces WHERE id=$1 RETURNING mac_address, boot_interface_id";
    // Park marked addresses before the row delete below removes the rest. A
    // parked row clears its interface_id, so the delete's interface-scoped
    // predicate no longer matches it. A wipe skips this so every address goes.
    if !release_reserved_addresses {
        crate::machine_interface_address::park_reserved(txn, *interface_id).await?;
    }
    crate::machine_interface_address::delete(txn, interface_id).await?;
    crate::dhcp_entry::delete(txn, interface_id).await?;
    // `machine_boot_override` references this row with no ON DELETE CASCADE, so a
    // leftover override otherwise fails the delete below with a foreign-key violation.
    // The override is meaningless once its interface is gone, so drop it here for every
    // caller rather than making each one remember.
    crate::machine_boot_override::clear(txn, *interface_id).await?;
    let deleted: Option<(MacAddress, Option<String>)> = sqlx::query_as(query)
        .bind(*interface_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    // Every row deletion retains the boot pair: the vendor-named Redfish
    // interface id is the one piece a future row for this MAC can't always
    // rediscover (after a DPU/NIC mode flip the BMC can report the id
    // without its MAC), so it outlives the row in `retained_boot_interfaces`
    // no matter which caller deleted it.
    if let Some((mac_address, Some(boot_interface_id))) = deleted {
        crate::retained_boot_interface::upsert(&mut *txn, mac_address, &boot_interface_id).await?;
    }

    record_deletion(txn).await
}

/// Record that machine interface data may have been invalidated so DHCP
/// servers restart and reload their configuration.
pub async fn record_deletion(txn: &mut PgConnection) -> Result<(), DatabaseError> {
    const QUERY: &str = "UPDATE machine_interfaces_deletion SET last_deletion=NOW() WHERE id = 1";
    sqlx::query(QUERY)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|error| DatabaseError::query(QUERY, error))
}

/// Find all machine interface IDs associated with a switch.
pub async fn find_ids_by_switch_id(
    conn: impl DbReader<'_>,
    switch_id: &SwitchId,
) -> Result<Vec<MachineInterfaceId>, DatabaseError> {
    let query = "SELECT id FROM machine_interfaces WHERE switch_id = $1";
    sqlx::query_as::<_, MachineInterfaceId>(query)
        .bind(switch_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Find all machine interface IDs associated with a power shelf.
pub async fn find_ids_by_power_shelf_id(
    conn: impl DbReader<'_>,
    power_shelf_id: &PowerShelfId,
) -> Result<Vec<MachineInterfaceId>, DatabaseError> {
    let query = "SELECT id FROM machine_interfaces WHERE power_shelf_id = $1";
    sqlx::query_as::<_, MachineInterfaceId>(query)
        .bind(power_shelf_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

#[async_trait::async_trait]
impl UsedIpResolver for UsedAdminNetworkIpResolver {
    // used_ips returns globally owned machine-interface addresses contained by
    // this segment's prefixes. Filtering by the owning interface's segment
    // would miss a static assignment that predates its containing managed
    // prefix.
    //
    // More specifically, this targets the `address` column of the
    // `machine_interface_addresses` table, where
    // `machine_interface_addresses_host_address_check` permits only /32 or
    // /128 host addresses.
    async fn used_ips(&self, conn: impl DbReader<'_>) -> Result<Vec<IpAddr>, DatabaseError> {
        // IpAddrContainer is a small private struct used
        // for binding the result of the subsequent SQL
        // query, so we can implement FromRow and return
        // a Vec<IpAddr> a bit more easily.
        #[derive(FromRow)]
        struct IpAddrContainer {
            address: IpAddr,
        }

        // Machine-interface addresses are normalized to host addresses, so
        // these inclusive prefix bounds are the same as subnet containment and
        // can use the btree index behind `machine_interface_addresses_address_key`.
        let query = "
SELECT mia.address
FROM network_prefixes np
JOIN machine_interface_addresses mia
  ON mia.address BETWEEN host(network(np.prefix))::inet
                     AND host(broadcast(np.prefix))::inet
WHERE np.segment_id = $1::uuid";

        let containers: Vec<IpAddrContainer> = sqlx::query_as(query)
            .bind(self.segment_id)
            .fetch_all(conn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;

        Ok(containers.iter().map(|c| c.address).collect())
    }

    // used_prefixes returns the used (or allocated) prefixes
    // for machine interfaces in a given network segment.
    //
    // NOTE(Chet): This is kind of a hack! Machine interfaces
    // aren't allocated prefixes other than a /32, and I think
    // it might be confusing if we added a `prefix` column to the
    // machine_interface_addresses table (since it's always
    // just going to be a /32 anyway).
    //
    // So, instead of database schema changes, this just gets all
    // of the used IPs and turns them into IpNetworks.
    //
    // This could also potentially just always return an error
    // saying its not implemented for machine_interfaces, BUT,
    // it keeps it cleaner knowing the IpAllocator works via
    // calling used_prefixes() regardless of who is using it.
    async fn used_prefixes(
        &self,
        conn: impl DbReader<'_>,
    ) -> Result<Vec<IpNetwork>, DatabaseError> {
        let used_ips = self.used_ips(conn).await?;
        let mut ip_networks: Vec<IpNetwork> = Vec::new();
        for used_ip in used_ips {
            // Use /32 for IPv4 host addresses, /128 for IPv6 host addresses.
            let prefix_len = match used_ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            let network = IpNetwork::new(used_ip, prefix_len).map_err(|e| {
                DatabaseError::new(
                    "machine_interface.used_prefixes",
                    sqlx::Error::Io(std::io::Error::other(e.to_string())),
                )
            })?;
            ip_networks.push(network);
        }
        Ok(ip_networks)
    }
}
