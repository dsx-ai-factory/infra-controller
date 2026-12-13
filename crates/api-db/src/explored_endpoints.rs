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

use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use const_format::concatcp;
use mac_address::MacAddress;
use model::firmware::FirmwareComponentType;
use model::machine::MachineInterfaceSnapshot;
use model::machine_boot_interface::{
    MachineBootInterface, MachineBootInterfaceTarget, canonical_redfish_boot_interface_id,
};
use model::machine_interface::InterfaceType;
use model::site_explorer::{
    EndpointExplorationReport, ExploredEndpoint, GPU_CHASSIS_ID_PREFIX, GpuChassisSku,
    HardwareClassCount, InitialBmcResetPhase, InitialResetPhase, PowerDrainState,
    PreingestionState, TimeSyncResetPhase,
};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, PgConnection, PgPool, Row};

use crate::db_read::DbReader;
use crate::{ConditionalWrite, DatabaseError, DbSessionGuard};

#[cfg(test)]
mod test_explicit_columns;

/// Validates a retained boot selector against the current endpoint assignment.
/// The caller must supply the report and interface for the probed address, and
/// reject any caller-supplied MAC that contradicts that assignment.
///
/// Anonymous leases need a matching manager and host NIC in the report. Managed
/// endpoints also require the NIC in their current inventory. Missing historical
/// identity permits inventory fallback, but contradictory identity returns `None`.
/// Only an unambiguous slot observed in the matching report and not contradicted
/// by inventory preserves a full pair; inventory alone preserves the MAC.
/// Database failures, including the 30-second inventory lookup deadline, return
/// an error rather than an absent target.
pub async fn boot_target_for_probe(
    pool: &PgPool,
    endpoint: &ExploredEndpoint,
    interface: &MachineInterfaceSnapshot,
) -> Result<Option<MachineBootInterfaceTarget>, DatabaseError> {
    let Some(target) = MachineBootInterfaceTarget::from_parts(
        endpoint.boot_interface_mac,
        endpoint
            .boot_interface_id
            .as_deref()
            .and_then(canonical_redfish_boot_interface_id)
            .map(str::to_owned),
    ) else {
        return Ok(None);
    };
    // Undeclared BMC leases remain Data until ingestion. They may use their
    // attested report, but a managed data interface is not its owner's BMC,
    // and a rack component cannot own a host boot target.
    if interface.switch_id.is_some()
        || interface.power_shelf_id.is_some()
        || (interface.interface_type == InterfaceType::Data && interface.machine_id.is_some())
    {
        return Ok(None);
    }
    let mac = target.mac_address();
    let report = &endpoint.report;
    if interface
        .machine_id
        .zip(report.machine_id)
        .is_some_and(|(current, reported)| current != reported)
    {
        return Ok(None);
    }
    let has_manager_identity = {
        let mut manager_macs = report
            .managers
            .iter()
            .flat_map(|manager| &manager.ethernet_interfaces)
            .filter_map(|nic| nic.mac_address)
            // Empty Redfish MAC strings deserialize as zero, not as identity.
            .filter(|mac| mac.bytes() != [0; 6])
            .peekable();
        let present = manager_macs.peek().is_some();
        if present && !manager_macs.any(|mac| mac == interface.mac_address) {
            return Ok(None);
        }
        present
    };
    let report_proves_mac = has_manager_identity && report.all_mac_addresses().contains(&mac);
    let mut slot_conflicts = false;
    let mac_is_current = match interface.machine_id {
        Some(owner) => {
            let inventory =
                inventory_boot_interfaces(pool, owner, std::time::Duration::from_secs(30)).await?;
            // Another BMC address can refresh inventory while this address
            // retains an older report. Conflicting IDs veto a pair; matching
            // cached IDs still cannot attest it without report evidence. Keep
            // other MACs in the query so an ID claimed by two NICs is ambiguous.
            slot_conflicts = inventory.iter().any(|(inventory_mac, id)| {
                let Some(id) = id.as_deref().and_then(canonical_redfish_boot_interface_id) else {
                    return false;
                };
                if *inventory_mac == mac {
                    Some(id) != target.interface_id()
                } else {
                    Some(id) == target.interface_id()
                }
            });
            inventory
                .iter()
                .any(|(inventory_mac, _)| *inventory_mac == mac)
        }
        None => report_proves_mac,
    };
    if !mac_is_current {
        return Ok(None);
    }

    // Inventory slot IDs can be restored by MAC after deletion, so matching
    // cached IDs do not prove that a slot still belongs to this endpoint.
    // Check both directions: one MAC must not name two slots, and one slot
    // must not name another MAC. Collection order must not decide the result.
    let mut slot_matches = false;
    for nic in report.systems.iter().flat_map(|s| &s.ethernet_interfaces) {
        let Some(id) = nic
            .id
            .as_deref()
            .and_then(canonical_redfish_boot_interface_id)
        else {
            continue;
        };
        if nic.mac_address == Some(mac) {
            slot_matches |= Some(id) == target.interface_id();
            slot_conflicts |= Some(id) != target.interface_id();
        } else if Some(id) == target.interface_id() {
            slot_conflicts = true;
        }
    }
    Ok(Some(
        if report_proves_mac && slot_matches && !slot_conflicts {
            target
        } else {
            MachineBootInterfaceTarget::MacOnly(mac)
        },
    ))
}

/// Return the owner's eligible NICs without letting a prediction override an
/// assignment in its network type. All MACs are needed to detect a native ID
/// claimed by another NIC; a row with no ID still proves MAC ownership.
async fn inventory_boot_interfaces(
    pool: &PgPool,
    owner: MachineId,
    timeout: std::time::Duration,
) -> Result<Vec<(MacAddress, Option<String>)>, DatabaseError> {
    const QUERY: &str = "SELECT mac_address, boot_interface_id FROM machine_interfaces
        WHERE machine_id = $1 AND interface_type != 'Bmc'
        UNION ALL
        SELECT p.mac_address, p.boot_interface_id FROM predicted_machine_interfaces p
        WHERE p.machine_id = $1 AND NOT EXISTS (
            SELECT 1 FROM machine_interfaces i
            JOIN network_segments s ON s.id = i.segment_id
            WHERE i.mac_address = p.mac_address
                AND s.network_segment_type = p.expected_network_segment_type
                AND (i.interface_type = 'Bmc' OR i.power_shelf_id IS NOT NULL
                    OR i.switch_id IS NOT NULL
                    OR (i.machine_id IS NOT NULL AND i.machine_id != p.machine_id))
        )";
    // Share SQLx's 30-second acquisition budget with query execution. This
    // optional preparation must not add an unbounded SQL wait before probing.
    // Discard an unfinished checkout so SQLx's asynchronous cleanup cannot
    // retain pool capacity while PostgreSQL is still blocked. This frees local
    // capacity, not necessarily the server session, before callers retry.
    tokio::time::timeout(timeout, async {
        let mut session = DbSessionGuard::acquire(pool).await?;
        let interfaces = sqlx::query_as(QUERY)
            .bind(owner)
            .fetch_all(session.as_pgconn())
            .await
            .map_err(|error| DatabaseError::query(QUERY, error))?;
        session.return_to_pool();
        Ok(interfaces)
    })
    .await
    .map_err(|error| {
        DatabaseError::query(
            QUERY,
            sqlx::Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, error)),
        )
    })?
}

// An in-flight exploration must retain requests queued while it was probing a
// BMC that is now suppressed. Keep this check in the report write transaction.
const KEEP_SUPPRESSED_EXPLORATION_REQUEST: &str = "exploration_requested AND EXISTS (
    SELECT 1 FROM machine_interface_addresses mia
    JOIN machine_interfaces mi ON mi.id = mia.interface_id
    JOIN bmc_suppressions s ON s.bmc_mac_address = mi.mac_address
    WHERE mia.address = explored_endpoints.address AND s.subsystem = 'site_explorer'
)";

#[derive(Debug)]
struct DbExploredEndpoint {
    /// The IP address of the node we explored
    address: std::net::IpAddr,
    /// The data we gathered about the endpoint
    report: EndpointExplorationReport,
    /// The version of `report`.
    /// Will increase every time the report gets updated.
    report_version: ConfigVersion,
    /// State within preingestion state machine
    preingestion_state: PreingestionState,
    /// Indicates that preingestion is waiting for site explorer to refresh the state
    waiting_for_explorer_refresh: bool,
    /// Whether exploration is queued. Pending requests remain queued while suppressed.
    exploration_requested: bool,
    /// The last time site explorer issued a redfish call to reset this BMC
    last_redfish_bmc_reset: Option<chrono::DateTime<chrono::Utc>>,
    /// The last time site explorer issued a ipmitool call to reset this BMC
    last_ipmitool_bmc_reset: Option<chrono::DateTime<chrono::Utc>>,
    /// The last time site explorer issued a redfish call to reboot this endpoint
    last_redfish_reboot: Option<chrono::DateTime<chrono::Utc>>,
    /// The last time site explorer issued a redfish call to power cycle this endpoint
    last_redfish_powercycle: Option<chrono::DateTime<chrono::Utc>>,
    /// whether this host is allowed to power on
    pause_ingestion_and_poweron: bool,
    /// Flag to prevent site explorer from taking remediation actions on redfish errors
    pause_remediation: bool,
    /// The MAC address of the boot interface (primary interface) for this host endpoint
    boot_interface_mac: Option<MacAddress>,
    /// The vendor-native Redfish interface id of the boot interface
    boot_interface_id: Option<String>,
}

impl<'r> FromRow<'r, PgRow> for DbExploredEndpoint {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let report: sqlx::types::Json<EndpointExplorationReport> =
            row.try_get("exploration_report")?;
        let preingestion_state: sqlx::types::Json<PreingestionState> =
            row.try_get("preingestion_state")?;
        let waiting_for_explorer_refresh = row.try_get("waiting_for_explorer_refresh")?;
        let exploration_requested = row.try_get("exploration_requested")?;
        let last_redfish_bmc_reset = row.try_get("last_redfish_bmc_reset")?;
        let last_ipmitool_bmc_reset = row.try_get("last_ipmitool_bmc_reset")?;
        let last_redfish_reboot = row.try_get("last_redfish_reboot")?;
        let last_redfish_powercycle = row.try_get("last_redfish_powercycle")?;
        let pause_ingestion_and_poweron = row.try_get("pause_ingestion_and_poweron")?;
        let pause_remediation = row.try_get("pause_remediation")?;
        let boot_interface_mac = row.try_get("boot_interface_mac")?;
        let boot_interface_id = row.try_get("boot_interface_id")?;
        Ok(DbExploredEndpoint {
            address: row.try_get("address")?,
            report: report.0,
            report_version: row.try_get("version")?,
            preingestion_state: preingestion_state.0,
            waiting_for_explorer_refresh,
            exploration_requested,
            last_redfish_bmc_reset,
            last_ipmitool_bmc_reset,
            last_redfish_reboot,
            last_redfish_powercycle,
            pause_ingestion_and_poweron,
            pause_remediation,
            boot_interface_mac,
            boot_interface_id,
        })
    }
}

impl From<DbExploredEndpoint> for ExploredEndpoint {
    fn from(endpoint: DbExploredEndpoint) -> Self {
        Self {
            address: endpoint.address,
            report: endpoint.report,
            report_version: endpoint.report_version,
            preingestion_state: endpoint.preingestion_state,
            waiting_for_explorer_refresh: endpoint.waiting_for_explorer_refresh,
            exploration_requested: endpoint.exploration_requested,
            last_redfish_bmc_reset: endpoint.last_redfish_bmc_reset,
            last_ipmitool_bmc_reset: endpoint.last_ipmitool_bmc_reset,
            last_redfish_reboot: endpoint.last_redfish_reboot,
            last_redfish_powercycle: endpoint.last_redfish_powercycle,
            pause_ingestion_and_poweron: endpoint.pause_ingestion_and_poweron,
            pause_remediation: endpoint.pause_remediation,
            boot_interface_mac: endpoint.boot_interface_mac,
            boot_interface_id: endpoint.boot_interface_id,
        }
    }
}

/// Returns endpoint IPs whose exploration reports match `filter`.
pub async fn find_ips(
    txn: impl DbReader<'_>,
    filter: model::site_explorer::ExploredEndpointSearchFilter,
) -> Result<Vec<IpAddr>, DatabaseError> {
    #[derive(Debug, Clone, Copy, FromRow)]
    struct ExploredEndpointIp(IpAddr);
    // grab list of IPs
    let mut builder = sqlx::QueryBuilder::new("SELECT address FROM explored_endpoints");
    if let Some(machine_id) = filter.machine_id {
        builder
            .push(" WHERE exploration_report->>'MachineId' = ")
            .push_bind(machine_id);
    }
    let query = builder.build_query_as();
    let ids: Vec<ExploredEndpointIp> = query
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints::find_ips", e))?;
    // Convert to Vec<IpAddr> and return.
    Ok(ids.iter().map(|id| id.0).collect())
}

pub async fn find_by_ips(
    db: impl DbReader<'_>,
    ips: Vec<IpAddr>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE address=ANY($1)";

    sqlx::query_as::<_, DbExploredEndpoint>(query)
        .bind(ips)
        .fetch_all(db)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints::find_by_ips", e))
}

/// Completed endpoint rows at `ips`, excluding missing and unfinished endpoints.
/// Completion is checked before report decoding. Empty input performs no read;
/// results have no defined order.
pub async fn find_preingestion_complete_by_ips(
    db: impl DbReader<'_>,
    ips: &[IpAddr],
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    if ips.is_empty() {
        return Ok(Vec::new());
    }

    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE address = ANY($1) AND preingestion_state->'state' = '\"complete\"'";

    sqlx::query_as::<_, DbExploredEndpoint>(query)
        .bind(ips)
        .fetch_all(db)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints::find_preingestion_complete_by_ips", e))
}

/// The exploration report recorded for the BMC at `ip`, or `None` before
/// site explorer has explored it.
pub async fn find_report_by_ip(
    db: impl DbReader<'_>,
    ip: IpAddr,
) -> Result<Option<EndpointExplorationReport>, DatabaseError> {
    Ok(find_by_ips(db, vec![ip])
        .await?
        .into_iter()
        .next()
        .map(|endpoint| endpoint.report))
}

/// Serial numbers and Redfish SKUs of the GPU chassis, whose IDs start with
/// [`GPU_CHASSIS_ID_PREFIX`], in the reports of the BMCs at `ips`, keyed by BMC
/// address. A chassis without a usable SKU is returned without one, so a caller
/// can tell that not every chassis with a serial reports a SKU. Chassis that
/// [`GpuChassisSku::from_reported`] does not treat as GPUs are omitted, and so are
/// BMCs without GPU chassis. Empty input performs no read.
pub async fn find_gpu_chassis_skus_by_ips(
    db: impl DbReader<'_>,
    ips: &[IpAddr],
) -> Result<HashMap<IpAddr, Vec<GpuChassisSku>>, DatabaseError> {
    if ips.is_empty() {
        return Ok(HashMap::new());
    }

    #[derive(FromRow)]
    struct GpuChassisSkuRow {
        address: IpAddr,
        serial_number: Option<String>,
        model: Option<String>,
        sku: Option<String>,
    }

    let query = "SELECT ee.address, chassis->>'SerialNumber' AS serial_number,
            chassis->>'Model' AS model, chassis->>'SKU' AS sku
        FROM explored_endpoints ee
        CROSS JOIN LATERAL jsonb_array_elements(ee.exploration_report->'Chassis') AS chassis
        WHERE ee.address = ANY($1)
          AND starts_with(chassis->>'Id', $2)";
    let rows = sqlx::query_as::<_, GpuChassisSkuRow>(query)
        .bind(ips)
        .bind(GPU_CHASSIS_ID_PREFIX)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    let mut skus_by_ip = HashMap::<IpAddr, Vec<GpuChassisSku>>::new();
    for row in rows {
        if let Some(gpu_chassis) =
            GpuChassisSku::from_reported(row.serial_number, row.model.as_deref(), row.sku)
        {
            skus_by_ip.entry(row.address).or_default().push(gpu_chassis);
        }
    }
    Ok(skus_by_ip)
}

// PostgreSQL's default trim removes only ASCII space. Match Rust's `str::trim`
// when selecting candidates, including its Unicode whitespace characters.
const PAIRING_SERIAL_TRIM_CHARACTERS: &str = concat!(
    "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}",
    "\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}",
    "\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}",
    "\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}",
);

// Keep the system IDs aligned with `model::site_explorer::is_bluefield_system`.
// All chassis serials can supply candidates; the model applies product-chassis
// eligibility and system-serial precedence after the read.
const FIND_BY_DPU_SERIAL_NUMBERS_QUERY: &str = r#"SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE exploration_report->'Systems'->0->>'Id' IN ('Bluefield', 'BlueField_0')
          AND EXISTS (
            SELECT 1 FROM (
                SELECT exploration_report->'Systems'->0->>'SerialNumber' AS serial
                UNION ALL
                SELECT chassis->>'SerialNumber'
                FROM jsonb_array_elements(exploration_report->'Chassis') AS chassis
            ) AS reported
            WHERE btrim(reported.serial, $2) = ANY($1)
          )"#;

/// Fetches all explored DPU endpoints matching the supplied trimmed `serials`.
/// Resolves the host-to-DPU serial join used by MLX inventory.
/// System serials take precedence over product-chassis serials, as defined by
/// [`EndpointExplorationReport::dpu_pairing_serial_number`]. Host endpoints with
/// a coincidentally matching serial are excluded.
/// Each address appears once; distinct endpoints sharing a serial are retained
/// so the caller can detect ambiguous associations. Empty input performs no read.
///
/// `exploration_report` is the constantly-rewritten site-exploration blob, so we
/// deliberately do not index this JSON path: DPU-endpoint cardinality per site is
/// low and this serves an occasional admin query, so a scoped scan beats taxing
/// the exploration write path with an expression index.
pub async fn find_by_dpu_serial_numbers(
    db: impl DbReader<'_>,
    serials: Vec<String>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    if serials.is_empty() {
        return Ok(Vec::new());
    }

    let endpoints = sqlx::query_as::<_, DbExploredEndpoint>(FIND_BY_DPU_SERIAL_NUMBERS_QUERY)
        .bind(&serials)
        .bind(PAIRING_SERIAL_TRIM_CHARACTERS)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints::find_by_dpu_serial_numbers", e))?;
    let requested_serials: HashSet<_> = serials.into_iter().collect();
    Ok(endpoints
        .into_iter()
        .map(ExploredEndpoint::from)
        .filter(|endpoint| {
            endpoint
                .report
                .dpu_pairing_serial_number()
                .is_some_and(|serial| requested_serials.contains(serial))
        })
        .collect())
}

/// find_all returns all explored endpoints that site explorer has been able to probe
pub async fn find_all(txn: impl DbReader<'_>) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints";

    sqlx::query_as::<_, DbExploredEndpoint>(query)
        .fetch_all(txn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_all", e))
}

/// The WHERE clause matching endpoints still in preingestion that are neither
/// waiting for a site-explorer refresh nor in an error state. If
/// LastExplorationError is completely nonexistent it is NULL; if it is there
/// and indicates a null value it is 'null'.
///
/// [`find_preingest_not_waiting_not_error`] and
/// [`count_preingest_not_waiting_not_error`] both build their queries from
/// this, so the row-returning and counting variants cannot drift apart.
const PREINGEST_NOT_WAITING_NOT_ERROR_WHERE: &str = "(preingestion_state IS NULL OR preingestion_state->'state' != '\"complete\"')
                            AND waiting_for_explorer_refresh = false
                            AND (exploration_report->'LastExplorationError' IS NULL OR exploration_report->'LastExplorationError' = 'null')";

/// find_preingest_not_waiting gets everything that is still in preingestion that isn't waiting for site explorer to refresh it again and isn't in an error state.
pub async fn find_preingest_not_waiting_not_error(
    txn: impl DbReader<'_>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    const QUERY: &str = concatcp!(
        "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE ",
        PREINGEST_NOT_WAITING_NOT_ERROR_WHERE
    );

    sqlx::query_as::<_, DbExploredEndpoint>(QUERY)
        .fetch_all(txn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_preingest_not_waiting", e))
}

/// Counts the endpoints still in preingestion that are neither waiting for a
/// site-explorer refresh nor in an error state.
///
/// Callers that only need the number of such endpoints (e.g. a metric gauge)
/// use this instead of `find_preingest_not_waiting_not_error(..).len()`: it runs
/// the same predicate but selects a scalar `count(*)`, so the database neither
/// returns nor decodes the per-row `exploration_report` jsonb blob. Unlike that
/// row-returning twin, the count also includes rows whose `exploration_report`
/// or `preingestion_state` would fail to deserialize (COUNT never decodes them)
/// — intentional for a metrics counter.
pub async fn count_preingest_not_waiting_not_error(
    txn: impl DbReader<'_>,
) -> Result<i64, DatabaseError> {
    const QUERY: &str = concatcp!(
        "SELECT count(*) FROM explored_endpoints
                        WHERE ",
        PREINGEST_NOT_WAITING_NOT_ERROR_WHERE
    );

    sqlx::query_scalar(QUERY).fetch_one(txn).await.map_err(|e| {
        DatabaseError::new(
            "explored_endpoints count_preingest_not_waiting_not_error",
            e,
        )
    })
}

/// The WHERE clause matching endpoints waiting on a firmware install.
///
/// [`find_preingest_installing`] and [`count_preingest_installing`] both build
/// their queries from this, so the row-returning and counting variants cannot
/// drift apart.
const PREINGEST_INSTALLING_WHERE: &str = "preingestion_state->'state' = '\"upgradefirmwarewait\"'";

/// find_preingest_installing returns the endpoints where we are waiting for firmware installs.
///
/// The metrics caller now uses [`count_preingest_installing`]; this
/// row-returning form remains for callers that need the endpoints themselves
/// and anchors the count's parity test.
pub async fn find_preingest_installing(
    txn: impl DbReader<'_>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    const QUERY: &str = concatcp!(
        "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE ",
        PREINGEST_INSTALLING_WHERE
    );

    sqlx::query_as::<_, DbExploredEndpoint>(QUERY)
        .fetch_all(txn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_preingest_installing", e))
}

/// Counts the endpoints waiting for a firmware install to finish.
///
/// The counting counterpart to [`find_preingest_installing`]: callers that only
/// need the number (e.g. a metric gauge) use this so the database returns a
/// single scalar rather than every matching row's `exploration_report` jsonb.
/// Unlike that row-returning twin, the count also includes rows whose
/// `exploration_report` or `preingestion_state` would fail to deserialize
/// (COUNT never decodes them) — intentional for a metrics counter.
pub async fn count_preingest_installing(txn: impl DbReader<'_>) -> Result<i64, DatabaseError> {
    const QUERY: &str = concatcp!(
        "SELECT count(*) FROM explored_endpoints WHERE ",
        PREINGEST_INSTALLING_WHERE
    );

    sqlx::query_scalar(QUERY)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints count_preingest_installing", e))
}

/// find_all_no_upgrades returns all explored endpoints that site explorer has been able to probe, but ignores anything currently undergoing an upgrade
pub async fn find_all_preingestion_complete(
    conn: impl DbReader<'_>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE preingestion_state->'state' = '\"complete\"'";

    sqlx::query_as::<_, DbExploredEndpoint>(query)
        .fetch_all(conn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_all_preingestion_complete", e))
}

/// find_all_by_ip returns a list of explored endpoints that match the ip (should be a list of one)
pub async fn find_all_by_ip(
    address: IpAddr,
    conn: impl DbReader<'_>,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE address = $1";

    sqlx::query_as::<_, DbExploredEndpoint>(query)
        .bind(address)
        .fetch_all(conn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_all_by_ip", e))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExploredBmcMetadata {
    pub vendor: Option<String>,
    pub ipmi_port: Option<u16>,
    pub serial_console_ssh_port: Option<u16>,
    pub serial_console_ipmi_port: Option<u16>,
}

pub async fn lookup_bmc_metadata_by_ip(
    address: IpAddr,
    db_reader: impl DbReader<'_>,
) -> Result<ExploredBmcMetadata, DatabaseError> {
    let query = "SELECT exploration_report ->> 'Vendor' AS vendor, \
                 exploration_report #>> '{Managers,0,IpmiPort}' AS ipmi_port, \
                 exploration_report #>> '{Systems,0,SerialConsoleSshPort}' AS serial_console_ssh_port, \
                 exploration_report #>> '{Systems,0,SerialConsoleIpmiPort}' AS serial_console_ipmi_port \
                 FROM explored_endpoints WHERE address = $1";

    #[derive(FromRow)]
    struct MetadataRow {
        vendor: Option<String>,
        ipmi_port: Option<String>,
        serial_console_ssh_port: Option<String>,
        serial_console_ipmi_port: Option<String>,
    }
    let metadata = sqlx::query_as::<_, MetadataRow>(query)
        .bind(address)
        .fetch_optional(db_reader)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints lookup_bmc_metadata_by_ip", e))?;

    let console_port = |value: Option<String>| {
        value
            .and_then(|v| v.parse::<std::num::NonZeroU16>().ok())
            .map(std::num::NonZeroU16::get)
    };
    Ok(
        metadata.map_or_else(ExploredBmcMetadata::default, |row| ExploredBmcMetadata {
            vendor: row.vendor,
            ipmi_port: row.ipmi_port.and_then(|port| port.parse().ok()),
            serial_console_ssh_port: console_port(row.serial_console_ssh_port),
            serial_console_ipmi_port: console_port(row.serial_console_ipmi_port),
        }),
    )
}

/// Reads the hardware class recorded for an endpoint, distinguishing a class
/// that was recorded from one that never was.
///
/// The outer `Option` is absence of the endpoint row, the inner one a row whose
/// column is still `NULL`. Both mean no exploration has recorded a class, so
/// callers treat them alike; keeping them apart here costs nothing and leaves
/// the query honest about what it read.
pub async fn lookup_hardware_class_by_ip(
    address: IpAddr,
    db_reader: impl DbReader<'_>,
) -> Result<Option<Option<String>>, DatabaseError> {
    let query = "SELECT hardware_class FROM explored_endpoints WHERE address = $1";

    sqlx::query_scalar(query)
        .bind(address)
        .fetch_optional(db_reader)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints lookup_hardware_class_by_ip", e))
}

/// Counts the explored endpoints under each hardware class, so a caller can
/// see which classes a site actually has before deciding what to profile.
///
/// The endpoints carrying no class come last, since `NULL` sorts last
/// ascending, and they are the ones no profile can cover.
///
/// A class that only `hardware_class_attesters` still names arrives at zero
/// rather than being left out. That table is append-only, so a class whose
/// endpoints were re-keyed or removed keeps its sets with nothing reporting
/// them, and counting endpoints alone would drop it from coverage entirely.
pub async fn hardware_class_counts(
    db_reader: impl DbReader<'_>,
) -> Result<Vec<HardwareClassCount>, DatabaseError> {
    // `IS NOT DISTINCT FROM` so the endpoints carrying no class join their own
    // `NULL` group, which plain equality would drop.
    let query = r#"
        SELECT classes.hardware_class, COUNT(endpoints.address) AS endpoints
        FROM (
            SELECT hardware_class FROM explored_endpoints
            UNION
            SELECT hardware_class FROM hardware_class_attesters
        ) classes
        LEFT JOIN explored_endpoints endpoints
            ON endpoints.hardware_class IS NOT DISTINCT FROM classes.hardware_class
        GROUP BY classes.hardware_class
        ORDER BY classes.hardware_class
    "#;

    sqlx::query_as(query)
        .fetch_all(db_reader)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints hardware_class_counts", e))
}

/// Whether any explored endpoint reports this hardware class.
///
/// Creating a profile is gated on this, because resolution reads the class off
/// an explored endpoint, so a profile keyed to a class nothing reports would sit
/// there looking applied while never being read.
pub async fn hardware_class_recorded(
    db_reader: impl DbReader<'_>,
    hardware_class: &str,
) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS (SELECT 1 FROM explored_endpoints WHERE hardware_class = $1)";

    sqlx::query_scalar(query)
        .bind(hardware_class)
        .fetch_one(db_reader)
        .await
        .map_err(|e| DatabaseError::new("explored_endpoints hardware_class_recorded", e))
}

/// The digest of the attester set a report carries, which is what the
/// endpoint's own column holds.
///
/// A report recording no `ComponentIntegrity` collection clears the column,
/// since the row mirrors the last exploration and a kept digest would count
/// the endpoint under a set its BMC no longer reports. A collection the BMC
/// advertised but could not serve is not that: the caller keeps the previous
/// digest, so a transient failure does not read as hardware losing its
/// attesters. An exploration that failed outright keeps its previous report,
/// and with it its digest, through [`try_update_last_exploration_error`].
fn attester_digest(report: &EndpointExplorationReport) -> Option<String> {
    report.attester_set().map(|set| set.digest)
}

/// Replaces an endpoint's report if its version still matches.
///
/// An applied write advances the report version, stores the supplied
/// `waiting_for_explorer_refresh`, and clears `exploration_requested` unless
/// Site Explorer is suppressed for the endpoint. The write stays in the
/// caller's transaction. A missing endpoint or changed report version returns
/// `NotApplied(EndpointReportNotCurrent)`; database failures remain errors.
pub async fn try_update(
    address: IpAddr,
    old_version: ConfigVersion,
    exploration_report: &EndpointExplorationReport,
    waiting_for_explorer_refresh: bool,
    txn: &mut PgConnection,
) -> Result<ConditionalWrite<(), EndpointReportNotCurrent>, DatabaseError> {
    let new_version = old_version.increment();
    let attester_digest = attester_digest(exploration_report);
    let query = concatcp!("
UPDATE explored_endpoints SET version=$1, exploration_report=$2, waiting_for_explorer_refresh=$3, exploration_requested = ", KEEP_SUPPRESSED_EXPLORATION_REQUEST, ", hardware_class=$4,
    attester_digest = CASE WHEN $5 THEN attester_digest ELSE $6 END
WHERE address=$7 AND version=$8");
    let query_result = sqlx::query(query)
        .bind(new_version)
        .bind(sqlx::types::Json(exploration_report))
        .bind(waiting_for_explorer_refresh)
        .bind(exploration_report.hardware_class.as_deref())
        .bind(exploration_report.component_integrity_unavailable)
        .bind(attester_digest)
        .bind(address)
        .bind(old_version)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(if query_result.rows_affected() > 0 {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(EndpointReportNotCurrent)
    })
}

/// `EndpointReportNotCurrent` means the endpoint is missing or its report version
/// no longer matches the version supplied by the caller. The write does not
/// distinguish these cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointReportNotCurrent;

/// `try_update_last_exploration_error` records a failure and its latency without
/// replacing the last successful exploration report.
///
/// An applied write advances the report version, sets `waiting_for_explorer_refresh`,
/// and clears `exploration_requested` unless Site Explorer is suppressed for the
/// endpoint, in the caller's transaction. A missing
/// endpoint or changed report version returns `NotApplied(EndpointReportNotCurrent)`;
/// database failures remain errors.
pub async fn try_update_last_exploration_error(
    address: IpAddr,
    old_version: ConfigVersion,
    error: &model::site_explorer::EndpointExplorationError,
    latency: std::time::Duration,
    txn: &mut PgConnection,
) -> Result<ConditionalWrite<(), EndpointReportNotCurrent>, DatabaseError> {
    let new_version = old_version.increment();
    let query = concatcp!(
        "UPDATE explored_endpoints
SET version=$1,
    exploration_report=jsonb_set(
        jsonb_set(exploration_report, '{LastExplorationError}', $2::jsonb, true),
        '{LastExplorationLatency}', $3::jsonb, true
    ),
    waiting_for_explorer_refresh=true,
    exploration_requested=",
        KEEP_SUPPRESSED_EXPLORATION_REQUEST,
        "
WHERE address=$4 AND version=$5"
    );
    let query_result = sqlx::query(query)
        .bind(new_version)
        .bind(sqlx::types::Json(error))
        .bind(sqlx::types::Json(&latency))
        .bind(address)
        .bind(old_version)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(if query_result.rows_affected() > 0 {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(EndpointReportNotCurrent)
    })
}

/// Clears the last known error in `explored_endpoints` for the BMC identified by IP.
///
/// Lock the endpoint while reading its report so a concurrent exploration
/// update either commits first and is preserved, or loses its optimistic update
/// after this clear commits.
pub async fn clear_last_known_error(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE address = $1 FOR UPDATE";
    let Some(row) = sqlx::query_as::<_, DbExploredEndpoint>(query)
        .bind(address)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
    else {
        return Ok(());
    };

    let mut report = row.report;
    report.last_exploration_error = None;
    match try_update(address, row.report_version, &report, true, txn).await? {
        ConditionalWrite::Applied(()) => {}
        ConditionalWrite::NotApplied(EndpointReportNotCurrent) => {
            return Err(DatabaseError::ConcurrentModificationError(
                "ExploredEndpoint",
                row.report_version.version_string(),
            ));
        }
    }

    Ok(())
}

/// `re_explore_if_version_matches` requests exploration without advancing the
/// report version, so an in-flight report can still be published.
///
/// Returns `Applied(())` when `exploration_requested` is set, including when it
/// was already set. A missing endpoint or changed report version returns
/// `NotApplied(EndpointReportNotCurrent)`; database failures remain errors.
pub async fn re_explore_if_version_matches(
    address: IpAddr,
    version: ConfigVersion,
    txn: &mut PgConnection,
) -> Result<ConditionalWrite<(), EndpointReportNotCurrent>, DatabaseError> {
    let query = "UPDATE explored_endpoints SET exploration_requested = true WHERE address = $1 AND version = $2 RETURNING address";
    let query_result: Result<(IpAddr,), _> = sqlx::query_as(query)
        .bind(address)
        .bind(version)
        .fetch_one(txn)
        .await;

    match query_result {
        Ok((_address,)) => Ok(ConditionalWrite::Applied(())),
        Err(e) => match e {
            sqlx::Error::RowNotFound => Ok(ConditionalWrite::NotApplied(EndpointReportNotCurrent)),
            e => Err(DatabaseError::query(query, e)),
        },
    }
}

/// set_waiting_for_explorer_refresh sets a flag that will be cleared next time try_update runs.
pub async fn set_waiting_for_explorer_refresh(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query =
        "UPDATE explored_endpoints SET waiting_for_explorer_refresh = true WHERE address = $1";
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Unconditionally set `exploration_requested = true` for a batch of BMC
/// addresses so the site explorer prioritises them on its next tick.
/// Addresses without a row in `explored_endpoints` are silently skipped.
pub async fn request_exploration_for_addresses(
    addresses: &[IpAddr],
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    if addresses.is_empty() {
        return Ok(());
    }
    let query =
        "UPDATE explored_endpoints SET exploration_requested = true WHERE address = ANY($1)";
    sqlx::query(query)
        .bind(addresses)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Sets `exploration_requested = true` on the BMC endpoints of `machine_id`
/// so the site explorer revisits the machine on its next tick. A machine
/// whose BMC interface has no address or no endpoint row is left alone.
pub(crate) async fn request_exploration_for_machine(
    machine_id: &MachineId,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET exploration_requested = true \
                 WHERE address IN (\
                     SELECT mia.address FROM machine_interfaces mi \
                     JOIN machine_interface_addresses mia ON mia.interface_id = mi.id \
                     WHERE mi.interface_type = 'Bmc' AND mi.machine_id = $1)";
    sqlx::query(query)
        .bind(machine_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

async fn set_preingestion(
    address: IpAddr,
    state: PreingestionState,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET preingestion_state = $1 WHERE address = $2";
    sqlx::query(query)
        .bind(sqlx::types::Json(&state))
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Set one preingestion state on every explored address for a physical BMC.
///
/// A BMC can have IPv4 and IPv6 endpoint rows. Rack firmware workflow state is
/// device-scoped, so callers update all known aliases together.
pub async fn set_preingestion_for_addresses(
    addresses: &[IpAddr],
    state: PreingestionState,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    if addresses.is_empty() {
        return Ok(());
    }

    let query = "UPDATE explored_endpoints SET preingestion_state = $1 WHERE address = ANY($2)";

    sqlx::query(query)
        .bind(sqlx::types::Json(&state))
        .bind(addresses)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}

pub async fn set_preingestion_recheck_versions(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::RecheckVersions;
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_initial_reset(
    address: IpAddr,
    phase: InitialResetPhase,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::InitialReset {
        phase,
        last_time: Utc::now(),
    };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_initial_bmc_reset(
    address: IpAddr,
    phase: InitialBmcResetPhase,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::InitialBMCReset { phase };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_set_ntp_servers(
    address: IpAddr,
    set_at: Option<DateTime<Utc>>,
    attempts: u32,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::SetNtpServers { set_at, attempts };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_time_sync_reset(
    address: IpAddr,
    phase: TimeSyncResetPhase,
    attempt: u32,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::TimeSyncReset {
        phase,
        last_time: Utc::now(),
        attempt,
    };
    set_preingestion(address, state, txn).await
}

/// The firmware check asked for one refreshed report; the endpoint waits in
/// `FirmwareCheckRefreshWait` and the check runs again on that report.
pub async fn set_preingestion_firmware_check_refresh_wait(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    set_preingestion(address, PreingestionState::FirmwareCheckRefreshWait, txn).await
}

pub async fn set_preingestion_recheck_versions_reason(
    address: IpAddr,
    reason: String,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::RecheckVersionsAfterFailure { reason };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_waittask(
    address: IpAddr,
    task_id: String,
    final_version: &str,
    upgrade_type: &FirmwareComponentType,
    power_drains_needed: Option<u32>,
    firmware_number: u32,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::UpgradeFirmwareWait {
        task_id,
        final_version: final_version.to_owned(),
        upgrade_type: *upgrade_type,
        power_drains_needed,
        firmware_number: Some(firmware_number),
    };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_reset_for_new_firmware(
    address: IpAddr,
    final_version: &str,
    upgrade_type: &FirmwareComponentType,
    power_drains_needed: Option<u32>,
    delay_until: Option<time::Duration>,
    last_power_drain_operation: Option<PowerDrainState>,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::ResetForNewFirmware {
        final_version: final_version.to_owned(),
        upgrade_type: *upgrade_type,
        power_drains_needed,
        delay_until: delay_until.map(|x| chrono::Utc::now().timestamp() + x.whole_seconds()),
        last_power_drain_operation,
    };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_new_reported_wait(
    address: IpAddr,
    final_version: &str,
    upgrade_type: &FirmwareComponentType,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::NewFirmwareReportedWait {
        final_version: final_version.to_owned(),
        upgrade_type: *upgrade_type,
        previous_reset_time: Some(Utc::now().timestamp()),
    };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_complete(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::Complete;
    set_preingestion(address, state, txn).await
}

pub async fn pregestion_hostboot_time_test(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = r#"UPDATE explored_endpoints SET preingestion_state = jsonb_set(preingestion_state, '{last_time}', '"2020-06-13T00:37:52.150893548Z"') WHERE address = $1"#;
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_preingestion_script_running(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::ScriptRunning;
    set_preingestion(address, state, txn).await
}

/// Queue BFB recovery with the DPU BMC MAC validated by the caller.
/// `None` preserves an unbound legacy state, which workers reject before another
/// copy or power-off; new requests must supply the resolved MAC.
pub async fn set_preingestion_bfb_recovery_needed(
    address: IpAddr,
    reason: String,
    host_bmc_ip: IpAddr,
    pre_copy_powercycle: bool,
    dpu_bmc_mac: Option<MacAddress>,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::BfbRecoveryNeeded {
        reason,
        host_bmc_ip,
        dpu_bmc_mac,
        pre_copy_powercycle,
    };
    set_preingestion(address, state, txn).await
}

/// Persist a BFB host power-cycle phase while retaining the queued DPU BMC MAC.
/// An unbound legacy recovery can restore host power, but cannot start another copy or power-off.
pub async fn set_preingestion_bfb_platform_powercycle(
    address: IpAddr,
    host_bmc_ip: IpAddr,
    phase: model::site_explorer::BfbPlatformPowercyclePhase,
    post_install: bool,
    dpu_bmc_mac: Option<MacAddress>,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::BfbPlatformPowercycle {
        host_bmc_ip,
        dpu_bmc_mac,
        phase,
        post_install,
    };
    set_preingestion(address, state, txn).await
}

/// Record BFB copy dispatch, retaining the DPU BMC MAC for recovery after a worker restart.
pub async fn set_preingestion_bfb_copy_in_progress(
    address: IpAddr,
    host_bmc_ip: IpAddr,
    dpu_bmc_mac: Option<MacAddress>,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::BfbCopyInProgress {
        started_at: Utc::now(),
        host_bmc_ip,
        dpu_bmc_mac,
    };
    set_preingestion(address, state, txn).await
}

/// Record BFB installation polling with the DPU BMC identity retained from copy dispatch.
pub async fn set_preingestion_bfb_installation_wait(
    address: IpAddr,
    host_bmc_ip: IpAddr,
    dpu_bmc_mac: Option<MacAddress>,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::BfbInstallationWait {
        started_at: Utc::now(),
        host_bmc_ip,
        dpu_bmc_mac,
    };
    set_preingestion(address, state, txn).await
}

pub async fn set_preingestion_failed(
    address: IpAddr,
    reason: String,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let state = PreingestionState::Failed { reason };
    set_preingestion(address, state, txn).await
}

/// `PreingestionResetNotApplicable` means the endpoint is missing or its
/// preingestion state is not `Failed`. The reset does not distinguish these cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreingestionResetNotApplicable;

/// `reset_failed_preingestion` resets `Failed` to `Initial` so preingestion can
/// run again when an operator clears an error. Other states remain untouched.
/// A missing or non-failed endpoint returns
/// `NotApplied(PreingestionResetNotApplicable)`; database failures remain errors.
pub async fn reset_failed_preingestion(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<ConditionalWrite<(), PreingestionResetNotApplicable>, DatabaseError> {
    let query = "
UPDATE explored_endpoints
SET preingestion_state = '{\"state\":\"initial\"}'
WHERE address = $1 AND preingestion_state->>'state' = 'failed'";
    let result = sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(if result.rows_affected() > 0 {
        ConditionalWrite::Applied(())
    } else {
        ConditionalWrite::NotApplied(PreingestionResetNotApplicable)
    })
}

pub async fn insert(
    address: IpAddr,
    exploration_report: &EndpointExplorationReport,
    pause_ingestion_and_poweron: bool,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "
        INSERT INTO explored_endpoints (address, exploration_report, version, exploration_requested, preingestion_state, pause_ingestion_and_poweron, hardware_class, attester_digest)
        VALUES ($1, $2::json, $3, false, '{\"state\":\"initial\"}', $4, $5, $6)
        ON CONFLICT DO NOTHING";
    sqlx::query(query)
        .bind(address)
        .bind(sqlx::types::Json(&exploration_report))
        .bind(ConfigVersion::initial())
        .bind(pause_ingestion_and_poweron)
        .bind(exploration_report.hardware_class.as_deref())
        .bind(attester_digest(exploration_report))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}

/// `lock_by_address` locks an existing endpoint until the caller's transaction
/// completes. The connection must be in a transaction. It returns whether the
/// row was locked; `false` does not prevent a later insert. Query failures
/// propagate to the caller.
pub async fn lock_by_address(
    txn: &mut PgConnection,
    address: IpAddr,
) -> Result<bool, DatabaseError> {
    let query = "SELECT address FROM explored_endpoints WHERE address = $1 FOR UPDATE";
    let address: Option<IpAddr> = sqlx::query_scalar(query)
        .bind(address)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(address.is_some())
}

pub async fn delete(txn: &mut PgConnection, address: IpAddr) -> Result<(), DatabaseError> {
    let query = r#"DELETE FROM explored_endpoints WHERE address=$1"#;
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map(|_| ())
        .map_err(|e| DatabaseError::query(query, e))
}

/// Locks existing endpoints in IP order, matching Site Explorer's batch update
/// lock order, then deletes them in bulk. The caller must use a transaction to
/// retain the locks through deletion. Endpoints inserted after the locking
/// query's snapshot are left for a later cleanup.
pub async fn delete_many(
    txn: &mut PgConnection,
    addresses: &[IpAddr],
) -> Result<(), DatabaseError> {
    // A bulk DELETE with ANY does not guarantee row-lock order. Fully consume
    // this query before deleting so every target row is already locked.
    let query = "SELECT address FROM explored_endpoints WHERE address = ANY($1) ORDER BY address FOR UPDATE";
    let locked_addresses: Vec<IpAddr> = sqlx::query_scalar(query)
        .bind(addresses)
        .fetch_all(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let query = "DELETE FROM explored_endpoints WHERE address = ANY($1)";
    sqlx::query(query)
        .bind(&locked_addresses)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// `find_by_mac_address` searches the System, Manager, and adapter Port MAC
/// inventory persisted in an exploration report.
///
/// NOTE: This function's query is designed to exactly match with the GIN index
/// explored_endpoints_mac_addresses_idx, to avoid a full scan of all endpoint reports. Do NOT
/// change this query without changing the index to match!
pub async fn find_by_mac_address(
    txn: impl DbReader<'_>,
    mac: MacAddress,
) -> Result<Vec<ExploredEndpoint>, DatabaseError> {
    let query = r#"
        SELECT
            address, exploration_report, version, preingestion_state,
            waiting_for_explorer_refresh, exploration_requested, last_redfish_bmc_reset,
            last_ipmitool_bmc_reset, last_redfish_reboot, last_redfish_powercycle,
            pause_ingestion_and_poweron, pause_remediation, boot_interface_mac, boot_interface_id
        FROM explored_endpoints
        WHERE (
            jsonb_path_query_array(exploration_report, '$.Systems[*].EthernetInterfaces[*].MACAddress')
            ||
            jsonb_path_query_array(exploration_report, '$.Managers[*].EthernetInterfaces[*].MACAddress')
            ||
            jsonb_path_query_array(exploration_report, '$.Chassis[*].NetworkAdapters[*].PortMacAddresses[*]')
        ) @> to_jsonb(ARRAY[$1]);
        "#;
    sqlx::query_as::<_, DbExploredEndpoint>(query)
        // NOTE: Don't just pass mac here, do our own string conversion. Postgres's string
        // conversion will omit zero-padding of the hex values (:1 instead of :01) and the
        // jsonb comparison breaks.
        .bind(mac.to_string())
        .fetch_all(txn)
        .await
        .map(|endpoints| endpoints.into_iter().map(Into::into).collect())
        .map_err(|e| DatabaseError::new("explored_endpoints find_freetext_in_report", e))
}

pub async fn set_last_redfish_bmc_reset(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET last_redfish_bmc_reset=NOW() WHERE address = $1;";
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_last_ipmitool_bmc_reset(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET last_ipmitool_bmc_reset=NOW() WHERE address = $1;";
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_last_redfish_reboot(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET last_redfish_reboot=NOW() WHERE address = $1;";
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_last_redfish_powercycle(
    address: IpAddr,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET last_redfish_powercycle=NOW() WHERE address = $1;";
    sqlx::query(query)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_pause_remediation(
    address: IpAddr,
    pause: bool,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET pause_remediation = $1 WHERE address = $2";
    sqlx::query(query)
        .bind(pause)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_boot_interface(
    address: IpAddr,
    boot_interface: &MachineBootInterface,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query = "UPDATE explored_endpoints SET boot_interface_mac = $1, boot_interface_id = $2 WHERE address = $3";
    sqlx::query(query)
        .bind(boot_interface.mac_address)
        .bind(&boot_interface.interface_id)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_pause_ingestion_and_poweron(
    address: IpAddr,
    value: bool,
    txn: &mut PgConnection,
) -> Result<(), DatabaseError> {
    let query =
        "UPDATE explored_endpoints SET pause_ingestion_and_poweron = $1 WHERE address = $2;";
    sqlx::query(query)
        .bind(value)
        .bind(address)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use model::site_explorer::{
        Chassis, ComputerSystem, EndpointExplorationError, EndpointType, NetworkAdapter,
    };

    use super::*;
    use crate::TransactionVending as _;

    /// Inventory fallback must prove the current host's data MAC. Predictions
    /// cannot override an assigned owner or BMC, and either inventory source
    /// can contradict a retained native ID without invalidating the MAC.
    #[crate::sqlx_test]
    async fn boot_target_inventory_respects_owner_and_prediction_conflicts(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use carbide_uuid::machine::{MachineIdSource, MachineType};
        use carbide_uuid::network::NetworkSegmentId;
        use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
        use model::machine_interface_address::InterfaceAssociationType;
        use model::network_segment::NetworkSegmentType;
        use model::predicted_machine_interface::NewPredictedMachineInterface;

        let owner = MachineId::new(MachineIdSource::Tpm, [41; 32], MachineType::Host);
        let other = MachineId::new(MachineIdSource::Tpm, [42; 32], MachineType::Host);
        let mac = |suffix| MacAddress::new([2, 0, 0, 0, 41, suffix]);
        let mut txn = pool.txn_begin().await?;
        for machine_id in [owner, other] {
            crate::machine::create(
                txn.as_mut(),
                None,
                &machine_id,
                ManagedHostState::Ready,
                None,
                CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
        }
        let segment: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ('boot-target-admin', 'V1-T0', $1) RETURNING id",
        )
        .bind(NetworkSegmentType::HostInband)
        .fetch_one(txn.as_mut())
        .await?;
        let underlay: NetworkSegmentId = sqlx::query_scalar(
            "INSERT INTO network_segments (name, version, network_segment_type)
             VALUES ('boot-target-underlay', 'V1-T0', $1) RETURNING id",
        )
        .bind(NetworkSegmentType::Underlay)
        .fetch_one(txn.as_mut())
        .await?;
        for (suffix, machine_id, segment_id, interface_type) in [
            // An assigned data interface is direct ownership evidence.
            (1, Some(owner), segment, InterfaceType::Data),
            // A BMC must not become a host boot NIC, even with a prediction.
            (2, Some(owner), segment, InterfaceType::Bmc),
            // Another machine's data interface is not evidence for this owner.
            (3, Some(other), segment, InterfaceType::Data),
            // A stale prediction must not hide a conflicting assigned owner.
            (5, Some(other), segment, InterfaceType::Data),
            // An unassigned lease can still be claimed by its owner's prediction.
            (6, None, segment, InterfaceType::Data),
            // MAC reuse in another network type does not contradict the prediction.
            (7, Some(other), underlay, InterfaceType::Data),
            // A second owned NIC can reveal a native ID reused across MACs.
            (10, Some(owner), segment, InterfaceType::Data),
        ] {
            sqlx::query(
                "INSERT INTO machine_interfaces (machine_id, association_type, segment_id,
                    mac_address, hostname, interface_type, primary_interface, boot_interface_id)
                 VALUES ($1, $2, $3, $4, $5, $6, false, 'NIC.Cached')",
            )
            .bind(machine_id)
            .bind(if machine_id.is_some() {
                InterfaceAssociationType::Machine
            } else {
                InterfaceAssociationType::None
            })
            .bind(segment_id)
            .bind(mac(suffix))
            .bind(format!("boot-target-{suffix}"))
            .bind(interface_type)
            .execute(txn.as_mut())
            .await?;
        }
        // Include a prediction-only NIC and a foreign prediction; neither has
        // an assigned row that could accidentally satisfy the other SQL arm.
        for (suffix, machine_id) in [
            (2, owner),
            (4, owner),
            (5, owner),
            (6, owner),
            (7, owner),
            (9, other),
        ] {
            crate::predicted_machine_interface::create_many(
                &[NewPredictedMachineInterface {
                    machine_id: &machine_id,
                    mac_address: mac(suffix),
                    expected_network_segment_type: NetworkSegmentType::HostInband,
                    boot_interface_id: Some("NIC.Cached"),
                    primary_interface: false,
                }],
                txn.as_mut(),
            )
            .await?;
        }
        txn.commit().await?;

        for (name, suffix, expected) in [
            ("owned data", 1, true),
            ("BMC plus prediction", 2, false),
            ("foreign data", 3, false),
            ("prediction only", 4, true),
            ("prediction contradicts assigned owner", 5, false),
            ("prediction with unassigned lease", 6, true),
            ("foreign row in different network type", 7, true),
            ("missing MAC", 8, false),
            ("foreign prediction", 9, false),
        ] {
            assert_eq!(
                inventory_boot_interfaces(&pool, owner, std::time::Duration::from_secs(30))
                    .await?
                    .iter()
                    .any(|(inventory_mac, _)| *inventory_mac == mac(suffix)),
                expected,
                "{name}",
            );
        }

        // This address retains an attested pair while a different BMC address
        // can update another NIC's inventory. The retained MAC remains owned.
        let address: IpAddr = "192.0.2.41".parse()?;
        let mut bmc = MachineInterfaceSnapshot::mock_with_mac(mac(0));
        bmc.interface_type = InterfaceType::Bmc;
        bmc.machine_id = Some(owner);
        let boot = MachineBootInterface {
            mac_address: mac(1),
            interface_id: "NIC.Retained".into(),
        };
        let report = EndpointExplorationReport {
            managers: vec![model::site_explorer::Manager {
                ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                    mac_address: Some(bmc.mac_address),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                    mac_address: Some(boot.mac_address),
                    id: Some(boot.interface_id.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut txn = pool.txn_begin().await?;
        insert(address, &report, false, &mut txn).await?;
        set_boot_interface(address, &boot, txn.as_mut()).await?;
        sqlx::query("UPDATE machine_interfaces SET boot_interface_id = $1 WHERE mac_address = $2")
            .bind(&boot.interface_id)
            .bind(boot.mac_address)
            .execute(txn.as_mut())
            .await?;
        txn.commit().await?;
        let endpoint = find_by_ips(&pool, vec![address])
            .await?
            .pop()
            .expect("persisted report and selector");
        for (name, suffix, query) in [
            // Assigned inventory must expose the reverse ID-to-MAC conflict.
            (
                "assigned NIC",
                10,
                "UPDATE machine_interfaces SET boot_interface_id = $1 WHERE machine_id = $2 AND mac_address = $3",
            ),
            // Predictions use a distinct SQL arm and must expose it too.
            (
                "predicted NIC",
                4,
                "UPDATE predicted_machine_interfaces SET boot_interface_id = $1 WHERE machine_id = $2 AND mac_address = $3",
            ),
        ] {
            assert_eq!(
                boot_target_for_probe(&pool, &endpoint, &bmc).await?,
                Some(MachineBootInterfaceTarget::Pair(boot.clone())),
                "{name}: unambiguous starting pair"
            );
            let updated = sqlx::query(query)
                .bind(&boot.interface_id)
                .bind(owner)
                .bind(mac(suffix))
                .execute(&pool)
                .await?;
            assert_eq!(
                updated.rows_affected(),
                1,
                "{name}: mutate the intended NIC"
            );
            assert_eq!(
                boot_target_for_probe(&pool, &endpoint, &bmc).await?,
                Some(MachineBootInterfaceTarget::MacOnly(boot.mac_address)),
                "{name}: another MAC claims the retained ID"
            );
            // Restore the first source so it cannot mask a missing second arm.
            sqlx::query(query)
                .bind("NIC.Cached")
                .bind(owner)
                .bind(mac(suffix))
                .execute(&pool)
                .await?;
        }
        Ok(())
    }

    /// A timed-out query must release local pool capacity while PostgreSQL is
    /// still blocked, so unrelated queries can progress. Unlocking permits the same retry.
    #[crate::sqlx_test]
    async fn boot_target_inventory_deadline_and_retry(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::time::Duration;

        use carbide_uuid::machine::{MachineIdSource, MachineType};

        use crate::db_read::PgPoolReader;

        let owner = MachineId::new(MachineIdSource::Tpm, [41; 32], MachineType::Host);
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(pool.connect_options().as_ref().clone())
            .await?;
        let mut blocker = pool.txn_begin().await?;
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(blocker.as_mut())
            .await?;
        sqlx::query("LOCK TABLE machine_interfaces IN ACCESS EXCLUSIVE MODE")
            .execute(blocker.as_mut())
            .await?;
        let mut lookup = Box::pin(inventory_boot_interfaces(
            &limited,
            owner,
            Duration::from_secs(10),
        ));
        let mut observer = PgPoolReader::from(pool.clone());
        // Observe a real checked-out query, not a timeout during acquisition.
        let blocked_pid = tokio::select! {
            result = &mut lookup => panic!("lookup finished before reaching the lock: {result:?}"),
            pid = crate::test_support::postgres::wait_for_blocked_query(
                &mut observer, blocker_pid, "FROM machine_interfaces",
            ) => pid,
        };
        let error = lookup
            .await
            .expect_err("inventory lookup must expire while the table is locked");
        assert!(matches!(error, DatabaseError::Sqlx(error)
            if matches!(error.source, sqlx::Error::Io(ref source) if source.kind() == std::io::ErrorKind::TimedOut)));

        // Keep the table lock held: normal SQLx return can retain the only
        // pool slot until that lock clears. A discarded checkout permits a
        // replacement to do unrelated publication work immediately.
        let replacement_pid: i32 = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&limited),
        )
        .await
        .expect("timeout must release pool capacity before the blocker commits")?;
        assert_ne!(replacement_pid, blocked_pid);
        blocker.rollback().await?;

        assert!(
            inventory_boot_interfaces(&limited, owner, Duration::from_secs(10))
                .await?
                .is_empty()
        );
        limited.close().await;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn completed_endpoint_reads_filter_addresses_and_state_before_decoding(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let [ipv4, ipv6, unfinished, unrelated, missing] = [
            "192.0.2.1",
            "2001:db8::1",
            "192.0.2.2",
            "192.0.2.3",
            "192.0.2.4",
        ]
        .map(|address| address.parse::<IpAddr>().unwrap());
        let mut txn = pool.txn_begin().await?;
        for address in [ipv4, ipv6, unfinished, unrelated] {
            insert(address, &Default::default(), false, &mut txn).await?;
        }
        for address in [ipv4, ipv6, unrelated] {
            set_preingestion_complete(address, &mut txn).await?;
        }
        // Neither a requested unfinished report nor an unrelated completed
        // report may enter the decoder, even with an unreadable stored format.
        sqlx::query(
            "UPDATE explored_endpoints SET exploration_report = '[]' WHERE address = ANY($1)",
        )
        .bind([unfinished, unrelated].as_slice())
        .execute(txn.as_mut())
        .await?;
        txn.commit().await?;

        let found =
            find_preingestion_complete_by_ips(&pool, &[ipv4, ipv6, unfinished, missing]).await?;
        assert_eq!(
            found
                .iter()
                .map(|endpoint| endpoint.address)
                .collect::<HashSet<_>>(),
            HashSet::from([ipv4, ipv6]),
        );
        assert_eq!(found.len(), 2);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn delete_many_follows_explorer_lock_order(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let low: IpAddr = "192.0.2.1".parse()?;
        let high: IpAddr = "2001:db8::1".parse()?;
        let late: IpAddr = "192.0.2.2".parse()?;
        let mut setup = pool.txn_begin().await?;
        // Reverse physical order as well as the deletion input order.
        for address in [high, low] {
            insert(address, &Default::default(), false, &mut setup).await?;
        }
        setup.commit().await?;

        let mut explorer = pool.txn_begin().await?;
        let explorer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(explorer.as_mut())
            .await?;
        assert!(lock_by_address(&mut explorer, low).await?);
        let mut observer = pool.acquire().await?;
        let deletion = async {
            let mut txn = pool.txn_begin().await?;
            // Exercise a heap scan so a bulk DELETE cannot accidentally pass
            // by using an index that happens to visit addresses in IP order.
            sqlx::query("SET LOCAL enable_indexscan = off")
                .execute(txn.as_mut())
                .await?;
            sqlx::query("SET LOCAL enable_bitmapscan = off")
                .execute(txn.as_mut())
                .await?;
            delete_many(&mut txn, &[high, low, high, late]).await?;
            txn.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let finish_exploration = async {
            crate::test_support::postgres::wait_for_blocked_query(
                &mut *observer,
                explorer_pid,
                "FROM explored_endpoints",
            )
            .await;
            // The deletion must wait on low before acquiring high, allowing
            // the explorer to finish its ascending batch without a deadlock.
            let locked: Option<IpAddr> = sqlx::query_scalar(
                "SELECT address FROM explored_endpoints WHERE address = $1 FOR UPDATE NOWAIT",
            )
            .bind(high)
            .fetch_optional(explorer.as_mut())
            .await?;
            assert_eq!(locked, Some(high));
            // This address was requested but absent from the locking snapshot.
            // The bulk deletion must not acquire a new, unordered lock on it.
            insert(late, &Default::default(), false, &mut explorer).await?;
            explorer.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let (deleted, explored) = tokio::time::timeout(std::time::Duration::from_secs(40), async {
            tokio::join!(deletion, finish_exploration)
        })
        .await?;
        deleted?;
        explored?;
        assert!(find_by_ips(&pool, vec![low, high]).await?.is_empty());
        assert_eq!(find_by_ips(&pool, vec![late]).await?.len(), 1);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn endpoint_lock_order_matches_rust_ip_order(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut addresses: Vec<IpAddr> = [
            "2001:db8::10",
            "192.0.2.10",
            "::ffff:192.0.2.1",
            "::1",
            "255.255.255.255",
            "0.0.0.0",
            "192.0.2.2",
            "2001:db8::2",
        ]
        .into_iter()
        .map(str::parse)
        .collect::<Result<_, _>>()?;
        let database_order: Vec<IpAddr> = sqlx::query_scalar(
            "SELECT address FROM unnest($1::inet[]) AS address ORDER BY address",
        )
        .bind(&addresses)
        .fetch_all(&pool)
        .await?;
        addresses.sort_unstable();
        assert_eq!(database_order, addresses);
        Ok(())
    }

    #[test]
    fn sql_serial_whitespace_matches_rust_trim() {
        let whitespace: String = (char::MIN..=char::MAX)
            .filter(|c| c.is_whitespace())
            .collect();
        assert_eq!(PAIRING_SERIAL_TRIM_CHARACTERS, whitespace);
    }

    #[crate::sqlx_test]
    async fn dpu_serial_lookup_uses_effective_pairing_serial(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct Case {
            scenario: &'static str,
            system_id: &'static str,
            system_serial: Option<&'static str>,
            chassis: &'static [(&'static str, &'static str)],
            candidate_expected: bool,
            expected: bool,
        }

        let cases = [
            Case {
                scenario: "one endpoint matching several serial fields",
                system_id: "BlueField_0",
                system_serial: Some("wanted"),
                chassis: &[("Card1", "wanted"), ("Bluefield_BMC", "wanted")],
                candidate_expected: true,
                expected: true,
            },
            Case {
                scenario: "leading ASCII whitespace in system serial",
                system_id: "Bluefield",
                system_serial: Some(" \twanted"),
                chassis: &[],
                candidate_expected: true,
                expected: true,
            },
            Case {
                scenario: "trailing Unicode whitespace in chassis serial",
                system_id: "Bluefield",
                system_serial: Some(""),
                chassis: &[("Bluefield_BMC", "wanted\u{00a0}")],
                candidate_expected: true,
                expected: true,
            },
            Case {
                scenario: "system serial wins over Card1 serial",
                system_id: "Bluefield",
                system_serial: Some("éwanted"),
                chassis: &[("Card1", "wanted")],
                candidate_expected: true,
                expected: false,
            },
            Case {
                scenario: "unrelated padded serial is not a candidate",
                system_id: "Bluefield",
                system_serial: Some("other "),
                chassis: &[],
                candidate_expected: false,
                expected: false,
            },
            Case {
                scenario: "component chassis is not a pairing source",
                system_id: "Bluefield",
                system_serial: None,
                chassis: &[("Bluefield_ERoT", "wanted")],
                candidate_expected: true,
                expected: false,
            },
            Case {
                scenario: "host serial is not a DPU candidate",
                system_id: "Host",
                system_serial: Some("wanted"),
                chassis: &[],
                candidate_expected: false,
                expected: false,
            },
            Case {
                scenario: "whitespace-only system serial allows chassis fallback",
                system_id: "Bluefield",
                system_serial: Some("\t\u{85} "),
                chassis: &[("Bluefield_BMC", "wanted")],
                candidate_expected: true,
                expected: true,
            },
        ];
        let mut txn = pool.txn_begin().await?;
        let mut addresses = Vec::new();
        for (index, case) in cases.iter().enumerate() {
            let address: IpAddr = format!("192.0.2.{}", index + 1).parse()?;
            let report = EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    id: case.system_id.to_string(),
                    serial_number: case.system_serial.map(str::to_string),
                    ..Default::default()
                }],
                chassis: case
                    .chassis
                    .iter()
                    .map(|(id, serial)| Chassis {
                        id: (*id).to_string(),
                        serial_number: Some((*serial).to_string()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            insert(address, &report, false, &mut txn).await?;
            addresses.push(address);
        }

        let candidates = sqlx::query_as::<_, DbExploredEndpoint>(FIND_BY_DPU_SERIAL_NUMBERS_QUERY)
            .bind(vec!["wanted"])
            .bind(PAIRING_SERIAL_TRIM_CHARACTERS)
            .fetch_all(txn.as_mut())
            .await?;
        let found = find_by_dpu_serial_numbers(&mut txn, vec!["wanted".to_string()]).await?;
        for (case, address) in cases.iter().zip(addresses) {
            assert_eq!(
                candidates.iter().filter(|ep| ep.address == address).count(),
                usize::from(case.candidate_expected),
                "SQL candidates: {}",
                case.scenario,
            );
            assert_eq!(
                found.iter().filter(|ep| ep.address == address).count(),
                usize::from(case.expected),
                "effective pairing serial: {}",
                case.scenario,
            );
        }
        assert_eq!(
            candidates.len(),
            cases.iter().filter(|c| c.candidate_expected).count()
        );
        assert_eq!(found.len(), cases.iter().filter(|c| c.expected).count());
        Ok(())
    }

    #[crate::sqlx_test]
    async fn gpu_chassis_sku_lookup_returns_requested_gpu_chassis(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        type ReportedChassis<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);
        fn report(chassis: &[ReportedChassis<'_>]) -> EndpointExplorationReport {
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                chassis: chassis
                    .iter()
                    .map(|(id, serial_number, model, sku)| Chassis {
                        id: (*id).to_string(),
                        serial_number: serial_number.map(str::to_string),
                        model: model.map(str::to_string),
                        sku: sku.map(str::to_string),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }
        }

        let gpu_bmc: IpAddr = "192.0.2.1".parse()?;
        let non_gpu_bmc: IpAddr = "192.0.2.2".parse()?;
        let unrequested_bmc: IpAddr = "192.0.2.3".parse()?;
        let gb300 = Some("NVIDIA GB300");
        let mut txn = pool.txn_begin().await?;
        let gpu_report = report(&[
            ("HGX_GPU_0", Some("1653A"), gb300, Some("0x6C070000")),
            ("HGX_GPU_1", Some("1653A"), gb300, Some("0x6D070000")),
            ("HGX_GPU_2", None, gb300, Some("NA")),
            ("HGX_GPU_3", Some("1653B"), None, Some("0x18000002")),
            ("HGX_CPU_0", Some("1653A"), gb300, Some("0x00000001")),
        ]);
        insert(gpu_bmc, &gpu_report, false, &mut txn).await?;
        let non_gpu_report = report(&[("Chassis_0", Some("1653A"), gb300, Some("0x6C070000"))]);
        insert(non_gpu_bmc, &non_gpu_report, false, &mut txn).await?;
        let unrequested_report = report(&[("HGX_GPU_0", Some("1653C"), gb300, Some("0x6D070000"))]);
        insert(unrequested_bmc, &unrequested_report, false, &mut txn).await?;

        let chassis = |serial_number: Option<&str>, sku: Option<&str>| GpuChassisSku {
            serial_number: serial_number.map(str::to_string),
            sku: sku.map(str::to_string),
        };
        // A chassis without a usable SKU or serial is still returned; one without
        // a model is not a GPU.
        assert_eq!(
            find_gpu_chassis_skus_by_ips(&mut txn, &[gpu_bmc, non_gpu_bmc]).await?,
            HashMap::from([(
                gpu_bmc,
                vec![
                    chassis(Some("1653A"), Some("0x6C070000")),
                    chassis(Some("1653A"), Some("0x6D070000")),
                    chassis(None, None),
                ],
            )]),
        );
        assert!(
            find_gpu_chassis_skus_by_ips(&mut txn, &[])
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn reset_failed_preingestion_reports_applied_or_not_applicable(pool: sqlx::PgPool) {
        struct Case {
            scenario: &'static str,
            state: Option<PreingestionState>,
            expected: ConditionalWrite<(), PreingestionResetNotApplicable>,
            expected_state: Option<PreingestionState>,
        }

        let cases = [
            Case {
                scenario: "failed preingestion resets",
                state: Some(PreingestionState::Failed {
                    reason: "firmware installation failed".to_string(),
                }),
                expected: ConditionalWrite::Applied(()),
                expected_state: Some(PreingestionState::Initial),
            },
            Case {
                scenario: "firmware installation stays in progress",
                state: Some(installing_state()),
                expected: ConditionalWrite::NotApplied(PreingestionResetNotApplicable),
                expected_state: Some(installing_state()),
            },
            Case {
                scenario: "missing endpoint is not created",
                state: None,
                expected: ConditionalWrite::NotApplied(PreingestionResetNotApplicable),
                expected_state: None,
            },
        ];

        for case in cases {
            let mut txn = pool.txn_begin().await.unwrap();
            let address = "10.0.4.1".parse().unwrap();
            if let Some(state) = case.state {
                seed_endpoint(&mut txn, "10.0.4.1", state).await;
            }

            assert_eq!(
                reset_failed_preingestion(address, &mut txn).await.unwrap(),
                case.expected,
                "{}",
                case.scenario,
            );
            let endpoints = find_all_by_ip(address, &mut txn).await.unwrap();
            assert_eq!(
                endpoints.first().map(|ep| &ep.preingestion_state),
                case.expected_state.as_ref(),
                "{}",
                case.scenario,
            );
            txn.rollback().await.unwrap();
        }
    }

    #[crate::sqlx_test]
    async fn reset_failed_preingestion_propagates_database_errors(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *txn)
            .await
            .unwrap();

        let error = reset_failed_preingestion("10.0.4.1".parse().unwrap(), &mut txn)
            .await
            .unwrap_err();
        let DatabaseError::Sqlx(query_error) = error else {
            panic!("expected a database error, got {error:?}");
        };
        let code = query_error.source.as_database_error().unwrap().code();
        assert_eq!(code.as_deref(), Some("25006"));
        txn.rollback().await.unwrap();
    }

    #[crate::sqlx_test]
    async fn re_exploration_request_preserves_report_version(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let address = "10.0.3.1".parse().unwrap();
        assert_eq!(
            re_explore_if_version_matches(address, ConfigVersion::initial(), &mut txn)
                .await
                .unwrap(),
            ConditionalWrite::NotApplied(EndpointReportNotCurrent)
        );
        insert(
            address,
            &EndpointExplorationReport::default(),
            false,
            &mut txn,
        )
        .await
        .unwrap();
        let endpoint = find_all_by_ip(address, &mut txn).await.unwrap().remove(0);

        assert_eq!(
            re_explore_if_version_matches(address, endpoint.report_version, &mut txn)
                .await
                .unwrap(),
            ConditionalWrite::Applied(())
        );

        let requested = find_all_by_ip(address, &mut txn).await.unwrap().remove(0);
        assert!(requested.exploration_requested);
        assert_eq!(requested.report_version, endpoint.report_version);
    }

    /// A failed first probe is persisted the way a report is: the row holds
    /// the error and the latency on a report without an endpoint type, starts
    /// in `Initial` at version one, and later failures advance it in place.
    /// The planner then sees a never-explored endpoint, not an unexplored
    /// interface.
    #[crate::sqlx_test]
    async fn a_failed_first_probe_persists_an_initial_row_that_later_failures_advance(
        pool: sqlx::PgPool,
    ) {
        let mut txn = pool.txn_begin().await.unwrap();
        let address: IpAddr = "10.0.5.1".parse().unwrap();
        let refused = EndpointExplorationError::ConnectionRefused {
            details: "connection refused".to_string(),
        };
        let mut report = EndpointExplorationReport::new_with_error(refused);
        report.last_exploration_latency = Some(std::time::Duration::from_millis(1500));
        insert(address, &report, false, &mut txn).await.unwrap();

        let inserted = find_all_by_ip(address, &mut txn).await.unwrap().remove(0);
        assert_eq!(inserted.report, report);
        assert_eq!(inserted.preingestion_state, PreingestionState::Initial);
        assert_eq!(inserted.report_version.version_nr(), 1);
        assert!(!inserted.waiting_for_explorer_refresh);

        let timeout = EndpointExplorationError::ConnectionTimeout {
            details: "deadline exceeded".to_string(),
            consecutive_count: 1,
        };
        let latency = std::time::Duration::from_secs(2);
        assert_eq!(
            try_update_last_exploration_error(
                address,
                inserted.report_version,
                &timeout,
                latency,
                &mut txn,
            )
            .await
            .unwrap(),
            ConditionalWrite::Applied(())
        );
        let retried = find_all_by_ip(address, &mut txn).await.unwrap().remove(0);
        assert_eq!(retried.report.endpoint_type, EndpointType::Unknown);
        assert_eq!(retried.report.last_exploration_error, Some(timeout));
        assert_eq!(retried.report.last_exploration_latency, Some(latency));
        assert_eq!(retried.report_version.version_nr(), 2);
        assert!(retried.waiting_for_explorer_refresh);
        txn.rollback().await.unwrap();
    }

    /// An `UpgradeFirmwareWait` state — the one the "installing" predicate keys
    /// on. Built from the real enum so the row-returning path can deserialize it.
    fn installing_state() -> PreingestionState {
        PreingestionState::UpgradeFirmwareWait {
            task_id: "task-1".to_string(),
            final_version: "1.2.3".to_string(),
            upgrade_type: FirmwareComponentType::default(),
            power_drains_needed: None,
            firmware_number: None,
        }
    }

    /// Inserts an explored endpoint with a fat, *decodable* `exploration_report`
    /// blob and the given preingestion `state`. Both are built from the real
    /// model types so the row-returning path can deserialize them — which is
    /// exactly the per-row cost the count path avoids.
    async fn seed_endpoint(txn: &mut PgConnection, addr: &str, state: PreingestionState) {
        // A real report with a deliberately large field, so the row-returning
        // path has genuine multi-KB jsonb to decode; the count path never
        // touches it.
        let report = EndpointExplorationReport {
            model: Some("x".repeat(4096)),
            ..Default::default()
        };
        sqlx::query(
            "INSERT INTO explored_endpoints (address, exploration_report, version, preingestion_state, waiting_for_explorer_refresh) \
             VALUES ($1::inet, $2, 'V1-T1733777281821769', $3, false)",
        )
        .bind(addr)
        .bind(sqlx::types::Json(report))
        .bind(sqlx::types::Json(state))
        .execute(&mut *txn)
        .await
        .expect("seed explored_endpoint");
    }

    /// `count_preingest_not_waiting_not_error` returns the same tally as
    /// `find_preingest_not_waiting_not_error(..).len()`. The win: the count
    /// query returns one scalar, whereas the find query returns every matching
    /// row and decodes each row's multi-KB `exploration_report` jsonb — so the
    /// win is rows + per-row jsonb decode, N -> 0.
    #[crate::sqlx_test]
    async fn count_matches_find_not_waiting_not_error(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        // Three endpoints still in preingestion (not complete), not waiting, no error.
        seed_endpoint(&mut txn, "10.0.0.1", PreingestionState::Initial).await;
        seed_endpoint(&mut txn, "10.0.0.2", PreingestionState::RecheckVersions).await;
        seed_endpoint(&mut txn, "10.0.0.3", installing_state()).await;
        // One that is complete -> excluded by the predicate.
        seed_endpoint(&mut txn, "10.0.0.4", PreingestionState::Complete).await;

        let rows = find_preingest_not_waiting_not_error(&mut *txn)
            .await
            .unwrap();
        let count = count_preingest_not_waiting_not_error(&mut *txn)
            .await
            .unwrap();

        assert_eq!(rows.len(), 3, "three endpoints match the predicate");
        assert_eq!(count, 3, "count agrees with the row count");
        assert_eq!(count, rows.len() as i64);
    }

    /// `count_preingest_installing` returns the same tally as
    /// `find_preingest_installing(..).len()` without returning/decoding the
    /// per-row jsonb reports.
    #[crate::sqlx_test]
    async fn count_matches_find_installing(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        seed_endpoint(&mut txn, "10.0.1.1", installing_state()).await;
        seed_endpoint(&mut txn, "10.0.1.2", installing_state()).await;
        // Not installing -> excluded.
        seed_endpoint(&mut txn, "10.0.1.3", PreingestionState::Initial).await;

        let rows = find_preingest_installing(&mut *txn).await.unwrap();
        let count = count_preingest_installing(&mut *txn).await.unwrap();

        assert_eq!(rows.len(), 2, "two endpoints are installing firmware");
        assert_eq!(count, 2, "count agrees with the row count");
        assert_eq!(count, rows.len() as i64);
    }

    async fn read_hardware_class(txn: &mut PgConnection, address: IpAddr) -> Option<String> {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT hardware_class FROM explored_endpoints WHERE address = $1",
        )
        .bind(address)
        .fetch_one(txn)
        .await
        .expect("read hardware_class")
    }

    async fn read_version(txn: &mut PgConnection, address: IpAddr) -> ConfigVersion {
        sqlx::query_scalar::<_, ConfigVersion>(
            "SELECT version FROM explored_endpoints WHERE address = $1",
        )
        .bind(address)
        .fetch_one(txn)
        .await
        .expect("read version")
    }

    /// Two classes in the shape exploration derives, so the tests key on what
    /// the column actually holds.
    const HARDWARE_CLASS: &str = "dell-inc_poweredge-r750";
    const OTHER_HARDWARE_CLASS: &str = "nvidia_dgx-gb200";

    fn report_with_class(hardware_class: Option<&str>) -> EndpointExplorationReport {
        EndpointExplorationReport {
            hardware_class: hardware_class.map(str::to_string),
            ..Default::default()
        }
    }

    /// The column has to carry the class from the report on both write paths,
    /// and hold no class where exploration determined none — absent is what
    /// tells an unclassified endpoint apart from one classified as
    /// unrecognised.
    #[crate::sqlx_test]
    async fn hardware_class_is_written_from_the_report(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let classified: IpAddr = "10.0.2.1".parse().unwrap();
        let unclassified: IpAddr = "10.0.2.2".parse().unwrap();

        insert(
            classified,
            &report_with_class(Some(HARDWARE_CLASS)),
            false,
            &mut txn,
        )
        .await
        .unwrap();
        assert_eq!(
            read_hardware_class(&mut txn, classified).await.as_deref(),
            Some(HARDWARE_CLASS),
        );

        // Re-exploring the endpoint as different hardware replaces the class.
        let version = read_version(&mut txn, classified).await;
        assert_eq!(
            try_update(
                classified,
                version,
                &report_with_class(Some(OTHER_HARDWARE_CLASS)),
                false,
                &mut txn,
            )
            .await
            .unwrap(),
            ConditionalWrite::Applied(()),
        );
        assert_eq!(
            read_hardware_class(&mut txn, classified).await.as_deref(),
            Some(OTHER_HARDWARE_CLASS),
        );

        insert(unclassified, &report_with_class(None), false, &mut txn)
            .await
            .unwrap();
        assert_eq!(read_hardware_class(&mut txn, unclassified).await, None);
    }

    /// The column counts endpoints per variant of a class, so it has to follow
    /// the report on both write paths. A BMC that stops reporting a collection
    /// clears it: keeping the old digest would count the endpoint under a set
    /// it no longer reports.
    #[crate::sqlx_test]
    async fn the_attester_digest_follows_the_report(pool: sqlx::PgPool) {
        fn report_with_attesters(ids: Option<&[&str]>) -> EndpointExplorationReport {
            EndpointExplorationReport {
                component_integrities: ids.map(|ids| {
                    ids.iter()
                        .map(|id| model::site_explorer::ComponentIntegrityEntry {
                            id: (*id).to_string(),
                            component_integrity_type: "SPDM".to_string(),
                            component_integrity_enabled: true,
                        })
                        .collect()
                }),
                ..Default::default()
            }
        }

        async fn read_attester_digest(txn: &mut PgConnection, address: IpAddr) -> Option<String> {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT attester_digest FROM explored_endpoints WHERE address = $1",
            )
            .bind(address)
            .fetch_one(txn)
            .await
            .expect("read attester_digest")
        }

        let mut txn = pool.txn_begin().await.unwrap();
        let address: IpAddr = "10.0.6.1".parse().unwrap();
        let eight_gpus = report_with_attesters(Some(&[
            "HGX_ERoT_GPU_0",
            "HGX_ERoT_GPU_1",
            "HGX_ERoT_GPU_2",
            "HGX_ERoT_GPU_3",
        ]));

        insert(address, &eight_gpus, false, &mut txn).await.unwrap();
        assert_eq!(
            read_attester_digest(&mut txn, address).await,
            eight_gpus.attester_set().map(|set| set.digest),
        );

        let version = read_version(&mut txn, address).await;
        assert_eq!(
            try_update(
                address,
                version,
                &report_with_attesters(None),
                false,
                &mut txn,
            )
            .await
            .unwrap(),
            ConditionalWrite::Applied(()),
        );
        assert_eq!(read_attester_digest(&mut txn, address).await, None);
    }

    /// A BMC that advertises the collection and then fails to serve it has
    /// reported nothing about its attesters, so the endpoint has to keep the
    /// digest it last observed. Clearing it would drop the endpoint out of its
    /// set's count and read as hardware losing its roots of trust.
    ///
    /// The same report re-keys the class, which is a change in how the BMC
    /// spells its manufacturer (§5.2) and not a statement about attesters.
    /// Retention therefore does not depend on the class holding still: the
    /// re-keyed class is the case where the endpoint most needs to stay
    /// counted under the set it still carries.
    #[crate::sqlx_test]
    async fn an_unavailable_collection_keeps_the_last_observed_digest(pool: sqlx::PgPool) {
        async fn read_class_and_digest(
            txn: &mut PgConnection,
            address: IpAddr,
        ) -> (Option<String>, Option<String>) {
            sqlx::query_as(
                "SELECT hardware_class, attester_digest FROM explored_endpoints WHERE address = $1",
            )
            .bind(address)
            .fetch_one(txn)
            .await
            .expect("read the class and digest")
        }

        let mut txn = pool.txn_begin().await.unwrap();
        let address: IpAddr = "10.0.6.2".parse().unwrap();
        let observed = EndpointExplorationReport {
            hardware_class: Some(HARDWARE_CLASS.to_string()),
            component_integrities: Some(vec![model::site_explorer::ComponentIntegrityEntry {
                id: "HGX_ERoT_GPU_0".to_string(),
                component_integrity_type: "SPDM".to_string(),
                component_integrity_enabled: true,
            }]),
            ..Default::default()
        };

        insert(address, &observed, false, &mut txn).await.unwrap();
        let (class, recorded) = read_class_and_digest(&mut txn, address).await;
        assert_eq!(class.as_deref(), Some(HARDWARE_CLASS));
        assert_eq!(recorded, observed.attester_set().map(|set| set.digest));

        let version = read_version(&mut txn, address).await;
        let unavailable = EndpointExplorationReport {
            hardware_class: Some(OTHER_HARDWARE_CLASS.to_string()),
            component_integrities: None,
            component_integrity_unavailable: true,
            ..Default::default()
        };
        assert_eq!(
            try_update(address, version, &unavailable, false, &mut txn)
                .await
                .unwrap(),
            ConditionalWrite::Applied(()),
        );

        assert_eq!(
            read_class_and_digest(&mut txn, address).await,
            (Some(OTHER_HARDWARE_CLASS.to_string()), recorded),
            "the re-keyed class moves and the digest it last observed survives"
        );
    }

    /// An operator reads this to decide what to profile, so every class the
    /// site has must arrive with an exact tally, and the endpoints carrying no
    /// class have to stay their own entry rather than joining one.
    ///
    /// A class only the append-only attester inventory still names has to
    /// arrive too, at zero, rather than dropping out of coverage entirely.
    #[crate::sqlx_test]
    async fn hardware_class_counts_tally_each_class_and_the_endpoints_without_one(
        pool: sqlx::PgPool,
    ) {
        const DEPARTED_HARDWARE_CLASS: &str = "lenovo_thinksystem-sr680a-v3";

        let mut txn = pool.txn_begin().await.unwrap();
        for (address, class) in [
            ("10.0.3.1", Some(HARDWARE_CLASS)),
            ("10.0.3.2", Some(HARDWARE_CLASS)),
            ("10.0.3.3", Some(OTHER_HARDWARE_CLASS)),
            ("10.0.3.4", None),
            ("10.0.3.5", None),
        ] {
            insert(
                address.parse().unwrap(),
                &report_with_class(class),
                false,
                &mut txn,
            )
            .await
            .unwrap();
        }

        // A set recorded for a class no endpoint reports any more, which is
        // what an endpoint re-keyed by a firmware update leaves behind.
        let departed_set = EndpointExplorationReport {
            component_integrities: Some(vec![model::site_explorer::ComponentIntegrityEntry {
                id: "ERoT_BMC_0".to_string(),
                component_integrity_type: "SPDM".to_string(),
                component_integrity_enabled: true,
            }]),
            ..Default::default()
        }
        .attester_set()
        .expect("a reported collection yields a set");
        crate::hardware_class_attesters::record(&mut txn, DEPARTED_HARDWARE_CLASS, &departed_set)
            .await
            .unwrap();

        let counts = hardware_class_counts(&mut *txn).await.unwrap();

        let tallied: Vec<_> = counts
            .iter()
            .map(|count| (count.hardware_class.as_deref(), count.endpoints))
            .collect();
        assert_eq!(
            tallied,
            [
                (Some(HARDWARE_CLASS), 2),
                (Some(DEPARTED_HARDWARE_CLASS), 0),
                (Some(OTHER_HARDWARE_CLASS), 1),
                (None, 2),
            ]
        );
    }

    /// Creating a profile is gated on this, so it has to answer for the exact
    /// class an endpoint recorded and for nothing else.
    #[crate::sqlx_test]
    async fn hardware_class_recorded_answers_for_the_classes_endpoints_carry(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        insert(
            "10.0.4.1".parse().unwrap(),
            &report_with_class(Some(HARDWARE_CLASS)),
            false,
            &mut txn,
        )
        .await
        .unwrap();

        assert!(
            hardware_class_recorded(&mut *txn, HARDWARE_CLASS)
                .await
                .unwrap()
        );
        assert!(
            !hardware_class_recorded(&mut *txn, OTHER_HARDWARE_CLASS)
                .await
                .unwrap()
        );
    }

    #[crate::sqlx_test]
    async fn find_by_mac_address_includes_adapter_ports(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let mac_address = "94:6d:ae:53:cb:9b".parse().unwrap();
        let address = "10.0.2.1".parse().unwrap();
        let report = EndpointExplorationReport {
            chassis: vec![Chassis {
                id: "Self".to_string(),
                network_adapters: vec![NetworkAdapter {
                    id: "1".to_string(),
                    port_mac_addresses: vec![mac_address],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        insert(address, &report, false, &mut txn).await.unwrap();

        let endpoints = find_by_mac_address(&mut *txn, mac_address).await.unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].address, address);
    }
}
