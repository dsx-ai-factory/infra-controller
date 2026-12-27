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

use std::collections::HashSet;
use std::net::IpAddr;

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_uuid::dpa_interface::DpaInterfaceId;
use carbide_uuid::machine::HostMachineId;
use config_version::ConfigVersion;
use mac_address::MacAddress;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::dpa_interface::{
    DpaInterface, DpaInterfaceControllerState, DpaInterfaceNetworkConfig, DpaSearchConfig,
    NewDpaInterface,
};
use model::pci::PciBdfOrderingKey;
use sqlx::PgConnection;

use super::DatabaseError;
use crate::db_read::DbReader;
use crate::{ConditionalWrite, ControllerStateNotCurrent};

pub async fn persist(
    value: NewDpaInterface,
    txn: &mut PgConnection,
) -> Result<DpaInterface, DatabaseError> {
    let network_config_version = ConfigVersion::initial();
    let network_config = DpaInterfaceNetworkConfig::default();
    let state_version = ConfigVersion::initial();
    let state = DpaInterfaceControllerState::Provisioning;
    let description = value.device_description.unwrap_or_default();

    let query = "INSERT INTO dpa_interfaces (machine_id, mac_address, network_config_version, network_config, controller_state_version, controller_state, device_type, pci_name, device_description, interface_type, interface_name)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING row_to_json(dpa_interfaces.*)";

    sqlx::query_as(query)
        .bind(value.machine_id)
        .bind(value.mac_address)
        .bind(network_config_version)
        .bind(sqlx::types::Json(&network_config))
        .bind(state_version)
        .bind(sqlx::types::Json(&state))
        .bind(value.device_type)
        .bind(value.pci_name)
        .bind(description)
        .bind(value.interface_type)
        .bind(value.interface_name)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Ensure an interface exists for the given `(machine_id, mac_address)`.
/// An existing live interface may replace its `/dev/mst/` locator with a
/// reported lowercase `dddd:bb:dd.f` PCI BDF. All other existing locators and
/// interface state are preserved, including on reports from older Scouts.
pub async fn ensure(
    value: NewDpaInterface,
    txn: &mut PgConnection,
) -> Result<DpaInterface, DatabaseError> {
    let network_config_version = ConfigVersion::initial();
    let network_config = DpaInterfaceNetworkConfig::default();
    let state_version = ConfigVersion::initial();
    let state = DpaInterfaceControllerState::Provisioning;
    let description = value.device_description.unwrap_or_default();
    // The shared parser owns PCI numeric bounds; the layout check restricts
    // this one-way locator upgrade to Scout's canonical spelling.
    let is_canonical_pci_name = matches!(
        value.pci_name.as_bytes(),
        [_, _, _, _, b':', _, _, b':', _, _, b'.', _]
    ) && value
        .pci_name
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b':' | b'.'))
        && PciBdfOrderingKey::from_bdf(&value.pci_name).is_ok();

    let insert_query = "INSERT INTO dpa_interfaces (machine_id, mac_address, network_config_version, network_config, controller_state_version, controller_state, device_type, pci_name, device_description, interface_type, interface_name)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            ON CONFLICT (machine_id, mac_address) DO UPDATE SET pci_name = EXCLUDED.pci_name
            WHERE dpa_interfaces.deleted IS NULL AND dpa_interfaces.pci_name LIKE '/dev/mst/%' AND $12
            RETURNING row_to_json(dpa_interfaces.*)";

    let result: Option<DpaInterface> = sqlx::query_as(insert_query)
        .bind(value.machine_id)
        .bind(value.mac_address)
        .bind(network_config_version)
        .bind(sqlx::types::Json(&network_config))
        .bind(state_version)
        .bind(sqlx::types::Json(&state))
        .bind(value.device_type)
        .bind(value.pci_name)
        .bind(description)
        .bind(value.interface_type)
        .bind(value.interface_name)
        .bind(is_canonical_pci_name)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(insert_query, e))?;

    // Return the inserted interface or the existing interface with its locator upgraded.
    if let Some(interface) = result {
        return Ok(interface);
    }

    // A locator that does not qualify for upgrade stays on the existing live interface.
    let select_query = "SELECT row_to_json(m.*) FROM (SELECT * FROM dpa_interfaces WHERE deleted IS NULL AND machine_id = $1 AND mac_address = $2) m";
    sqlx::query_as(select_query)
        .bind(value.machine_id)
        .bind(value.mac_address)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(select_query, e))
}

// Update the last_hb_time field with the current timestamp for the given DPA interface
// and return the DPA Interface ID
pub async fn update_last_hb_time(
    value: &DpaInterface,
    txn: &mut PgConnection,
) -> Result<DpaInterfaceId, DatabaseError> {
    let query = "UPDATE dpa_interfaces SET last_hb_time = NOW() WHERE id = $1::uuid
                RETURNING id";

    sqlx::query_as(query)
        .bind(value.id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

// Update the underlay or the overlay ip address of the given DPA interface object
pub async fn update_ip(
    value: DpaInterface,
    underlay: bool,
    txn: &mut PgConnection,
) -> Result<DpaInterfaceId, DatabaseError> {
    let mut builder = sqlx::QueryBuilder::new("Update dpa_interfaces SET ");

    if underlay {
        builder.push(" underlay_ip=");
        builder.push_bind(value.underlay_ip.unwrap());
    } else {
        builder.push(" overlay_ip=");
        builder.push_bind(value.overlay_ip.unwrap());
    }

    builder.push(" WHERE id=");
    builder.push_bind(value.id);

    builder.push(" RETURNING id");

    builder
        .build_query_as()
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))
}

pub async fn find_ids(txn: impl DbReader<'_>) -> Result<Vec<DpaInterfaceId>, DatabaseError> {
    let query = "SELECT id from dpa_interfaces WHERE deleted is NULL";

    let results: Vec<DpaInterfaceId> = {
        sqlx::query_as(query)
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?
    };

    Ok(results)
}

// Given an IP address, find and return the DPA interface that has the given IP
// as its underlay or overlay IP address.
pub async fn find_by_ip(
    txn: impl DbReader<'_>,
    ipaddr: IpAddr,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    let query = "SELECT row_to_json(m.*) from (select * from dpa_interfaces
        WHERE deleted is NULL AND underlay_ip = $1 or overlay_ip = $2) m";

    let results: Vec<DpaInterface> = {
        sqlx::query_as(query)
            .bind(ipaddr)
            .bind(ipaddr)
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?
    };

    Ok(results)
}

// get_for_pci_name gets the DpaInterface for a specific device
// on a machine, based on its PCI name, which may be either the PCIe
// address or /dev/mst address.
//
// Returns exactly one DpaInterface, or an error if none or multiple
// are found, because multiple would not make sense.
pub async fn get_for_pci_name(
    txn: impl DbReader<'_>,
    machine_id: &HostMachineId,
    pci_name: &str,
) -> Result<DpaInterface, DatabaseError> {
    let query = "SELECT row_to_json(m.*) from (select * from dpa_interfaces WHERE deleted is NULL AND machine_id = $1 AND pci_name = $2) m";

    let results: Vec<DpaInterface> = sqlx::query_as(query)
        .bind(machine_id)
        .bind(pci_name)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    match results.len() {
        0 => Err(DatabaseError::NotFoundError {
            kind: "dpa_interface",
            id: format!("machine_id={machine_id}, pci_name={pci_name}"),
        }),
        1 => Ok(results.into_iter().next().unwrap()),
        n => Err(DatabaseError::Internal {
            message: format!(
                "expected 1 dpa_interface for machine_id={machine_id}, pci_name={pci_name}, found {n}"
            ),
        }),
    }
}

// Find a DPA Interface given its mac address. When we receive messages from the MQTT broker,
// the topic contains the mac address, and we look up the interface based on that mac address.
pub async fn find_by_mac_addr(
    txn: impl DbReader<'_>,
    maddr: &MacAddress,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    let query = "SELECT row_to_json(m.*) from (select * from dpa_interfaces WHERE deleted is NULL AND mac_address = $1) m";

    let results: Vec<DpaInterface> = {
        sqlx::query_as(query)
            .bind(maddr)
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?
    };

    Ok(results)
}

/// update_device_info updates the device_info JSONB column and
/// timestamp for a DPA interface, storing the full MlxDeviceInfo as
/// reported by the device. Called on every device report so that the
/// latest hardware info (part_number, psid, fw_version_current, etc)
/// is always available.
pub async fn update_device_info(
    txn: &mut PgConnection,
    machine_id: HostMachineId,
    pci_name: &str,
    device_info: &MlxDeviceInfo,
) -> Result<(), DatabaseError> {
    let query = "UPDATE dpa_interfaces SET device_info = $1::jsonb, device_info_ts = NOW() WHERE machine_id = $2 AND pci_name = $3 AND deleted IS NULL";
    sqlx::query(query)
        .bind(sqlx::types::Json(device_info))
        .bind(machine_id)
        .bind(pci_name)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn update_card_state(
    txn: &mut PgConnection,
    value: DpaInterface,
) -> Result<DpaInterfaceId, DatabaseError> {
    let query = "UPDATE dpa_interfaces SET card_state = $1::json WHERE id = $2::uuid
                RETURNING id";

    sqlx::query_as(query)
        .bind(sqlx::types::Json(&value.card_state))
        .bind(value.id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// The `only_svpc` and `only_astra` filters are mutually exclusive.
fn validate_search_config(search_config: &DpaSearchConfig) -> Result<(), DatabaseError> {
    if search_config.only_svpc && search_config.only_astra {
        return Err(DatabaseError::Internal {
            message: "only_svpc and only_astra cannot be true at the same time".to_string(),
        });
    }
    Ok(())
}

/// Finds the live DPA interfaces on one host. The SVPC and Astra filters are mutually exclusive.
pub async fn find_by_machine_id(
    txn: impl DbReader<'_>,
    machine_id: HostMachineId,
    search_config: DpaSearchConfig,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    validate_search_config(&search_config)?;

    let mut builder = sqlx::QueryBuilder::new(
        "SELECT row_to_json(m.*) from (select * from dpa_interfaces WHERE deleted is NULL AND machine_id = ",
    );
    builder.push_bind(machine_id);

    if search_config.only_svpc {
        builder.push(" AND interface_type = 'Svpc'");
    }

    if search_config.only_astra {
        builder.push(" AND interface_type = 'Astra'");
    }

    builder.push(") m");

    let results: Vec<DpaInterface> = {
        builder
            .build_query_as()
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::query(builder.sql(), e))?
    };

    Ok(results)
}

/// Load a host's SVPC cards while locking each row for observation merging.
/// The caller must keep this transaction through the dependent card-state writes;
/// ID ordering prevents concurrent multi-card reports from reversing lock order.
pub async fn find_svpc_by_machine_id_for_update(
    txn: &mut PgConnection,
    machine_id: HostMachineId,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    let query = "SELECT row_to_json(card.*) FROM (
        SELECT * FROM dpa_interfaces
        WHERE deleted IS NULL AND machine_id = $1 AND interface_type = 'Svpc'
        ORDER BY id FOR UPDATE
    ) card";
    sqlx::query_as(query)
        .bind(machine_id)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Keep the prepared Scout commands on their original card revisions and PCI routes
/// until handout commits. A DPA controller may already hold a card before it needs
/// the host, so a busy row defers the batch instead of waiting behind that controller.
pub async fn try_lock_svpc_handout(
    txn: &mut PgConnection,
    host: HostMachineId,
    prepared: &mut [&DpaInterface],
) -> Result<bool, DatabaseError> {
    prepared.sort_unstable_by_key(|card| card.id);
    let ids: Vec<_> = prepared.iter().map(|card| card.id).collect();
    let query = "SELECT id, controller_state_version, pci_name, device_info FROM dpa_interfaces
                 WHERE machine_id=$1 AND id=ANY($2) AND interface_type='Svpc' AND deleted IS NULL
                 ORDER BY id FOR SHARE SKIP LOCKED";
    #[derive(sqlx::FromRow)]
    struct HandoutCard {
        id: DpaInterfaceId,
        controller_state_version: ConfigVersion,
        pci_name: String,
        device_info: Option<sqlx::types::Json<MlxDeviceInfo>>,
    }
    // These are the report fields used to select an S-VPC firmware image.
    fn firmware_inputs(
        device: &MlxDeviceInfo,
    ) -> (&Option<String>, &Option<String>, &Option<String>) {
        (
            &device.part_number,
            &device.psid,
            &device.fw_version_current,
        )
    }
    let current: Vec<HandoutCard> = sqlx::query_as(query)
        .bind(host)
        .bind(ids)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(current.len() == prepared.len()
        && current.iter().zip(prepared.iter()).all(|(live, card)| {
            live.id == card.id
                && live.controller_state_version == card.controller_state.version
                && live.pci_name == card.pci_name
                && (card.controller_state.value != DpaInterfaceControllerState::ApplyFirmware
                    || live.device_info.as_deref().map(firmware_inputs)
                        == card.device_info.as_ref().map(firmware_inputs))
        }))
}

/// Batch-load DPA interfaces for many machines in a single query.
///
/// This is the set-oriented counterpart to [`find_by_machine_id`]: callers that
/// have already batch-loaded a group of hosts can attach every host's DPA
/// interfaces with one round trip instead of one query per machine. The returned
/// map is keyed by machine id; a machine with no interfaces simply has no entry
/// (callers default such machines to an empty list).
pub async fn find_by_machine_ids(
    txn: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
    search_config: DpaSearchConfig,
) -> Result<std::collections::HashMap<HostMachineId, Vec<DpaInterface>>, DatabaseError> {
    validate_search_config(&search_config)?;

    // No machines means no interfaces; skip the round trip entirely.
    if machine_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    let mut builder = sqlx::QueryBuilder::new(
        "SELECT row_to_json(m.*) from (select * from dpa_interfaces WHERE deleted is NULL AND machine_id = ANY(",
    );
    builder.push_bind(machine_ids);
    builder.push(")");

    if search_config.only_svpc {
        builder.push(" AND interface_type = 'Svpc'");
    }

    if search_config.only_astra {
        builder.push(" AND interface_type = 'Astra'");
    }

    builder.push(") m");

    let interfaces: Vec<DpaInterface> = builder
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))?;

    Ok(interfaces.into_iter().fold(
        std::collections::HashMap::<HostMachineId, Vec<DpaInterface>>::new(),
        |mut by_machine, interface| {
            by_machine
                .entry(interface.machine_id)
                .or_default()
                .push(interface);
            by_machine
        },
    ))
}

/// A SpectrumX attachment-selector group projected from non-deleted DPA interfaces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpectrumXDeviceCapability {
    /// The non-empty device description used as the attachment `device` selector.
    pub device: String,
    /// The number of interfaces in the group. Valid `device_instance` selectors
    /// are `0..count`, resolved in PCI-name order during attachment allocation.
    pub count: u32,
}

/// Batch-load SpectrumX attachment-selector inventory for a set of host machines.
///
/// This intentionally projects and aggregates only the fields needed by
/// machine capability discovery instead of loading complete DPA-interface rows,
/// whose configuration and device-info JSON can be substantially wider. This
/// inventory does not represent site-level SpectrumX enablement or readiness.
pub async fn find_spectrum_x_capabilities_by_machine_ids(
    txn: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
) -> Result<std::collections::HashMap<HostMachineId, Vec<SpectrumXDeviceCapability>>, DatabaseError>
{
    if machine_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    #[derive(sqlx::FromRow)]
    struct SpectrumXCapabilityRow {
        machine_id: HostMachineId,
        device: String,
        count: i64,
    }

    let query = "SELECT machine_id, device_description AS device, COUNT(*) AS count
        FROM dpa_interfaces
        WHERE deleted IS NULL
          AND machine_id = ANY($1)
          AND device_description IS NOT NULL
          AND device_description <> ''
        GROUP BY machine_id, device_description
        ORDER BY machine_id, device_description";
    let rows = sqlx::query_as::<_, SpectrumXCapabilityRow>(query)
        .bind(machine_ids)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    let mut capabilities_by_machine =
        std::collections::HashMap::<HostMachineId, Vec<SpectrumXDeviceCapability>>::new();
    for row in rows {
        let count = row
            .count
            .try_into()
            .map_err(|error| DatabaseError::Internal {
                message: format!(
                    "SpectrumX interface count {} for machine {} and device {:?} does not fit in u32: {error}",
                    row.count, row.machine_id, row.device,
                ),
            })?;
        capabilities_by_machine
            .entry(row.machine_id)
            .or_default()
            .push(SpectrumXDeviceCapability {
                device: row.device,
                count,
            });
    }

    Ok(capabilities_by_machine)
}

pub async fn find_by_ids(
    txn: impl DbReader<'_>,
    dpa_ids: &[DpaInterfaceId],
    include_history: bool,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    let mut builder = if include_history {
        sqlx::QueryBuilder::new("select row_to_json(m.*) from
                (SELECT si.*, COALESCE(history_agg.json, '[]'::json) AS history FROM dpa_interfaces si
                LEFT JOIN LATERAL (
                SELECT h.object_id, json_agg(json_build_object('interface_id', h.object_id, 'state', h.state::text, 'state_version', h.state_version,
                'timestamp', h.timestamp) ORDER BY h.id ASC) AS json FROM dpa_interface_state_history h WHERE h.object_id = si.id::text GROUP BY h.object_id ) AS history_agg ON true
                WHERE deleted is NULL")
    } else {
        sqlx::QueryBuilder::new(
            "SELECT row_to_json(m.*) from (select * from dpa_interfaces WHERE deleted is NULL",
        )
    };

    builder.push(" AND id = ANY(");
    builder.push_bind(dpa_ids);
    builder.push(")) m");

    builder
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|err: sqlx::Error| DatabaseError::query(builder.sql(), err))
}

// Given a DPA Interface ID, return a vector of the DPA Interface structures
// of all the DPAs in the same host machine.
pub async fn get_dpas_in_machine(
    conn: impl DbReader<'_>,
    id: DpaInterfaceId,
) -> Result<Vec<DpaInterface>, DatabaseError> {
    // let query = "SELECT * row_to_json(m.*) from (select * from dpa_interfaces e
    // deleted is NULL AND machine_id = (SELECT machine_id from dpa_interfaces WHERE id = $1)) m";
    let query = "SELECT row_to_json(m)
                        FROM dpa_interfaces m
                        JOIN dpa_interfaces d ON d.id = $1
                        WHERE m.deleted IS NULL
                        AND m.machine_id = d.machine_id";

    let results: Vec<DpaInterface> = {
        sqlx::query_as(query)
            .bind(id)
            .fetch_all(conn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?
    };

    Ok(results)
}

// Return true if all the dpas in the same machine as the given dpa (self) are in the
// same state. Return false otherwise.
// Use this in places where we need to move the DPAs in lockstep (i.e. all the DPAs have
// to be in the same state before we move to the next state).
pub async fn all_dpa_states_in_sync(
    value: &DpaInterface,
    conn: impl DbReader<'_>,
) -> Result<bool, DatabaseError> {
    let dpas_vec = get_dpas_in_machine(conn, value.id).await?;

    for dpa in &dpas_vec {
        if dpa.controller_state.value != value.controller_state.value {
            return Ok(false);
        }
    }

    Ok(true)
}

/// `try_update_controller_state` updates the DPA controller state when its
/// version matches `expected_version`, replacing that version with `new_version`.
///
/// Returns `NotApplied(ControllerStateNotCurrent)` if the row is missing or its
/// version differs. `new_version` must advance `expected_version`; the caller must
/// commit any surrounding transaction. Database failures are returned as errors.
///
/// An Astra card leaving `Assigned` clears `overlay_ip` in the same statement,
/// because the address Weave handed out belongs to the tenancy the card is
/// leaving. An SVPC card keeps its `overlay_ip`, which DHCP owns instead.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    id: DpaInterfaceId,
    expected_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &DpaInterfaceControllerState,
) -> Result<ConditionalWrite<(), ControllerStateNotCurrent>, DatabaseError> {
    let query = "UPDATE dpa_interfaces SET controller_state_version=$1, controller_state=$2::json, overlay_ip=CASE WHEN $5 OR interface_type <> 'Astra' THEN overlay_ip ELSE NULL END where id=$3::uuid AND controller_state_version=$4 returning id";
    let result = sqlx::query_as::<_, DpaInterfaceId>(query)
        .bind(new_version)
        .bind(sqlx::types::Json(new_state))
        .bind(id)
        .bind(expected_version)
        .bind(matches!(new_state, DpaInterfaceControllerState::Assigned))
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(match result {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

/// `update_astra_overlay_ip` records in `overlay_ip` the host address DOCA Weave
/// assigned to an attached Astra card, reported back to Core by the DPU agent.
/// On an SVPC card the same column is DHCP's, so the statement never touches one.
///
/// The statement carries the `assigned` guard itself rather than trusting the
/// caller's snapshot: the DPA controller can retire the tenancy, and clear the
/// column, between the caller reading the interface and writing here. A card
/// that is no longer assigned is left untouched.
pub async fn update_astra_overlay_ip(
    txn: &mut PgConnection,
    id: DpaInterfaceId,
    host_ipv4: IpAddr,
) -> Result<(), DatabaseError> {
    let query = "UPDATE dpa_interfaces SET overlay_ip=$1 WHERE id=$2::uuid AND interface_type = 'Astra' AND controller_state->>'state' = 'assigned'";
    sqlx::query(query)
        .bind(host_ipv4)
        .bind(id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    id: DpaInterfaceId,
    outcome: PersistentStateHandlerOutcome,
) -> Result<(), DatabaseError> {
    let query = "UPDATE dpa_interfaces SET controller_state_outcome=$1::json WHERE id=$2";
    sqlx::query(query)
        .bind(sqlx::types::Json(outcome))
        .bind(id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn delete(value: DpaInterface, txn: &mut PgConnection) -> Result<(), DatabaseError> {
    let query = "delete from dpa_interfaces where id=$1";
    sqlx::query(query)
        .bind(value.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
        .map(|_| ())
}

pub async fn is_machine_dpa_capable(
    conn: impl DbReader<'_>,
    machine_id: HostMachineId,
) -> Result<bool, DatabaseError> {
    let result = batch_is_machine_dpa_capable(conn, &[machine_id]).await?;
    Ok(result.contains(&machine_id))
}

/// Batch check which machines are DPA capable.
/// Returns a HashSet of machine IDs that have DPA interfaces.
pub async fn batch_is_machine_dpa_capable(
    conn: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
) -> Result<HashSet<HostMachineId>, DatabaseError> {
    if machine_ids.is_empty() {
        return Ok(HashSet::new());
    }

    let query = "SELECT DISTINCT machine_id FROM dpa_interfaces
                 WHERE deleted IS NULL AND machine_id = ANY($1)";

    Ok(sqlx::query_scalar(query)
        .bind(machine_ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
        .into_iter()
        .collect())
}

/// `DpaNetworkConfigNotCurrent` means the interface is missing or its network
/// config version no longer matches the snapshot. The write does not distinguish
/// these cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpaNetworkConfigNotCurrent;

/// `try_update_network_config` updates the desired DPA network configuration and
/// advances its version when it matches `expected_version`.
///
/// Returns `Applied(interface_id)` when the update applies, or
/// `NotApplied(DpaNetworkConfigNotCurrent)` if the interface is missing or its
/// version differs. The caller must commit any surrounding transaction.
/// Database failures are returned as errors.
pub async fn try_update_network_config(
    txn: &mut PgConnection,
    interface_id: &DpaInterfaceId,
    expected_version: ConfigVersion,
    new_state: &DpaInterfaceNetworkConfig,
) -> Result<ConditionalWrite<DpaInterfaceId, DpaNetworkConfigNotCurrent>, DatabaseError> {
    let next_version = expected_version.increment();

    let query = "UPDATE dpa_interfaces SET network_config_version=$1, network_config=$2::json
            WHERE id=$3::uuid AND network_config_version=$4
            RETURNING id";
    let result: Option<DpaInterfaceId> = sqlx::query_as(query)
        .bind(next_version)
        .bind(sqlx::types::Json(new_state))
        .bind(interface_id)
        .bind(expected_version)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(match result {
        Some(interface_id) => ConditionalWrite::Applied(interface_id),
        None => ConditionalWrite::NotApplied(DpaNetworkConfigNotCurrent),
    })
}

#[cfg(test)]
mod test {
    use std::net::IpAddr;
    use std::str::FromStr;

    use carbide_libmlx_model::device::info::MlxDeviceInfo;
    use carbide_test_support::query_counter::count_queries;
    use carbide_uuid::dpa_interface::DpaInterfaceId;
    use carbide_uuid::machine::{
        HostMachineId as MachineId, MachineId as GenericMachineId, MachineIdSource, MachineType,
    };
    use mac_address::MacAddress;
    use model::dpa_interface::{
        CardState, DpaInterface, DpaInterfaceControllerState, DpaInterfaceNetworkConfig,
        DpaInterfaceType, DpaLockMode, DpaSearchConfig, NewDpaInterface,
    };
    use model::machine::ManagedHostState;

    use super::{DpaNetworkConfigNotCurrent, try_update_network_config};
    use crate::{ConditionalWrite, TransactionVending as _, machine};

    /// The observation loader must return only this host's SVPC cards in ID
    /// order. Fixed IDs keep insertion order from accidentally proving sorting.
    #[crate::sqlx_test]
    async fn host_interface_queries_filter_by_type_and_return_svpc_ids_in_order(
        pool: sqlx::PgPool,
    ) {
        let hosts: [MachineId; 2] = [1, 2].map(|byte| {
            GenericMachineId::new(
                MachineIdSource::ProductBoardChassisSerial,
                [byte; 32],
                MachineType::Host,
            )
            .try_into()
            .unwrap()
        });
        let mut txn = pool.txn_begin().await.unwrap();
        for host in hosts {
            machine::create(&mut txn, None, &host, ManagedHostState::Ready, None, 2)
                .await
                .unwrap();
        }
        for (ordinal, host, interface_type) in [
            (2, hosts[0], DpaInterfaceType::Svpc),
            (1, hosts[0], DpaInterfaceType::Svpc),
            (3, hosts[0], DpaInterfaceType::Astra),
            (4, hosts[1], DpaInterfaceType::Svpc),
        ] {
            let id = DpaInterfaceId::from(uuid::Uuid::from_u128(u128::from(ordinal)));
            sqlx::query(
                "INSERT INTO dpa_interfaces
                 (id, machine_id, mac_address, device_type, pci_name, interface_type)
                 VALUES ($1, $2, $3, 'SuperNIC', $4, $5)",
            )
            .bind(id)
            .bind(host)
            .bind(MacAddress::from([0, 0x11, 0x22, 0x33, 0x44, ordinal]))
            .bind(format!("0000:{ordinal:02x}:00.0"))
            .bind(interface_type)
            .execute(&mut *txn)
            .await
            .unwrap();
        }
        txn.commit().await.unwrap();

        let mut txn = pool.txn_begin().await.unwrap();
        for (only_svpc, only_astra, expected) in
            [(true, false, &[1, 2][..]), (false, true, &[3][..])]
        {
            let config = DpaSearchConfig {
                only_svpc,
                only_astra,
            };
            let cards = super::find_by_machine_id(&mut *txn, hosts[0], config)
                .await
                .unwrap();
            let mut ids: Vec<_> = cards.into_iter().map(|card| card.id).collect();
            ids.sort_unstable();
            let expected: Vec<_> = expected
                .iter()
                .map(|&id| DpaInterfaceId::from(uuid::Uuid::from_u128(id)))
                .collect();
            assert_eq!(
                ids, expected,
                "only_svpc={only_svpc}, only_astra={only_astra}"
            );
        }
        let invalid = DpaSearchConfig {
            only_svpc: true,
            only_astra: true,
        };
        assert!(matches!(
            super::find_by_machine_id(&mut *txn, hosts[0], invalid).await,
            Err(crate::DatabaseError::Internal { .. })
        ));

        let cards = super::find_svpc_by_machine_id_for_update(&mut txn, hosts[0])
            .await
            .unwrap();
        assert_eq!(
            cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            [1, 2].map(|id| DpaInterfaceId::from(uuid::Uuid::from_u128(id)))
        );
        txn.commit().await.unwrap();
    }

    /// Query-count regression guard for the batched DPA-interface loader.
    ///
    /// This test is the deliverable of the N+1 fix: it seeds several machines,
    /// each with one interface, and asserts that loading them via the
    /// per-machine [`find_by_machine_id`] loop issues one query *per machine*
    /// (the N+1), while the batched [`find_by_machine_ids`] issues exactly one
    /// query regardless of how many machines are involved. The per-machine
    /// count is asserted to equal N so that a future regression that quietly
    /// reintroduces per-row queries fails loudly.
    #[crate::sqlx_test]
    async fn find_by_machine_ids_issues_one_query(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Seed helper: create `n` distinct machines, each with exactly one
        // dpa_interface, and return their ids. Each MachineId is minted from a
        // per-index hardware hash (the same shape as the `test_machine_id`
        // helpers elsewhere in the tree), so every id is distinct and valid.
        async fn seed(
            pool: &sqlx::PgPool,
            offset: usize,
            n: usize,
        ) -> Result<Vec<MachineId>, Box<dyn std::error::Error>> {
            let mut ids = Vec::with_capacity(n);
            let mut txn = pool.txn_begin().await?;
            for i in offset..(offset + n) {
                let mut hash = [0u8; 32];
                hash[..8].copy_from_slice(&(i as u64).to_be_bytes());
                let id: MachineId = GenericMachineId::new(
                    MachineIdSource::ProductBoardChassisSerial,
                    hash,
                    MachineType::Host,
                )
                .try_into()
                .unwrap();
                machine::create(&mut txn, None, &id, ManagedHostState::Ready, None, 2).await?;
                crate::dpa_interface::persist(
                    NewDpaInterface {
                        machine_id: id,
                        mac_address: MacAddress::from([
                            0x00,
                            0x11,
                            0x22,
                            0x33,
                            (i >> 8) as u8,
                            i as u8,
                        ]),
                        device_type: "Bluefield 3".to_string(),
                        pci_name: format!("{i:02x}:00.0"),
                        device_description: None,
                        interface_type: DpaInterfaceType::Svpc,
                        interface_name: None,
                    },
                    &mut txn,
                )
                .await?;
                ids.push(id);
            }
            txn.commit().await?;
            Ok(ids)
        }

        // ---- Scenario 1: N = 5 ----
        const N: usize = 5;
        let ids = seed(&pool, 0, N).await?;

        // BEFORE: the per-machine loop (the N+1 pattern).
        let (per_machine, before): (std::collections::HashMap<MachineId, Vec<_>>, usize) = {
            let pool = &pool;
            let ids = &ids;
            count_queries(async move {
                let mut out = std::collections::HashMap::new();
                for id in ids {
                    let v = crate::dpa_interface::find_by_machine_id(
                        pool,
                        *id,
                        DpaSearchConfig::default(),
                    )
                    .await
                    .unwrap();
                    out.insert(*id, v);
                }
                out
            })
            .await
        };
        println!("BEFORE (per-machine loop, N={N}): {before} queries");

        // BITE-CHECK: the per-machine loop MUST issue one query per machine.
        // If this reads 0, the counter is not observing sqlx events; if it
        // reads 1, the counter is under-counting. Either way, fail loudly.
        assert_eq!(
            before, N,
            "per-machine loop should issue exactly N={N} queries (the N+1 pattern being fixed); \
             a count of 0 means the query counter isn't seeing sqlx::query events"
        );

        // AFTER: the batched loader.
        let (batched, after) = {
            let pool = &pool;
            let ids = &ids;
            count_queries(async move {
                crate::dpa_interface::find_by_machine_ids(pool, ids, DpaSearchConfig::default())
                    .await
                    .unwrap()
            })
            .await
        };
        println!("AFTER (batched find_by_machine_ids, N={N}): {after} queries");
        assert_eq!(after, 1, "batched loader must issue exactly one query");

        // Correctness: the batched map holds the same interfaces (by id) as the
        // per-machine loop produced, for every machine.
        for id in &ids {
            let mut expected: Vec<_> = per_machine[id].iter().map(|i| i.id).collect();
            let mut got: Vec<_> = batched
                .get(id)
                .map(|v| v.iter().map(|i| i.id).collect())
                .unwrap_or_default();
            expected.sort();
            got.sort();
            assert_eq!(
                got, expected,
                "batched result for machine {id} must match the per-machine loop"
            );
        }

        // ---- Scenario 2: N = 10, batched count STILL 1 (constant, not linear) ----
        const N2: usize = 10;
        let ids2 = seed(&pool, 100, N2).await?;

        // Re-confirm the per-machine loop scales linearly at N2 as well, so the
        // "constant vs linear" contrast is anchored on both sides.
        let ((), before2) = {
            let pool = &pool;
            let ids2 = &ids2;
            count_queries(async move {
                for id in ids2 {
                    crate::dpa_interface::find_by_machine_id(pool, *id, DpaSearchConfig::default())
                        .await
                        .unwrap();
                }
            })
            .await
        };
        println!("BEFORE (per-machine loop, N={N2}): {before2} queries");
        assert_eq!(
            before2, N2,
            "per-machine loop should issue exactly N={N2} queries"
        );

        let (batched2, after2) = {
            let pool = &pool;
            let ids2 = &ids2;
            count_queries(async move {
                crate::dpa_interface::find_by_machine_ids(pool, ids2, DpaSearchConfig::default())
                    .await
                    .unwrap()
            })
            .await
        };
        println!("AFTER (batched find_by_machine_ids, N={N2}): {after2} queries");
        assert_eq!(
            after2, 1,
            "batched loader must issue exactly one query regardless of N"
        );
        assert_eq!(
            batched2.len(),
            N2,
            "every seeded machine should appear in the batched result"
        );

        // ---- Scenario 3: N = 0, no query at all ----
        // An empty id slice short-circuits before building the query, matching
        // the sibling batch helpers.
        let (batched_empty, empty_count) = {
            let pool = &pool;
            count_queries(async move {
                crate::dpa_interface::find_by_machine_ids(pool, &[], DpaSearchConfig::default())
                    .await
                    .unwrap()
            })
            .await
        };
        println!("EMPTY (batched find_by_machine_ids, N=0): {empty_count} queries");
        assert_eq!(
            empty_count, 0,
            "empty input must return without issuing any query"
        );
        assert!(
            batched_empty.is_empty(),
            "empty input must produce an empty map"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn network_config_requires_current_interface(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
        let interface = super::persist(
            NewDpaInterface {
                machine_id,
                mac_address: "00:11:22:33:44:55".parse()?,
                device_type: "SuperNIC".to_string(),
                pci_name: "0000:cc:00.0".to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Svpc,
                interface_name: None,
            },
            &mut txn,
        )
        .await?;
        txn.commit().await?;

        let old_version = interface.network_config.version;
        let desired = DpaInterfaceNetworkConfig {
            use_admin_network: Some(false),
            ..Default::default()
        };
        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            try_update_network_config(&mut txn, &interface.id, old_version, &desired).await?,
            ConditionalWrite::Applied(interface.id)
        );
        txn.commit().await?;

        for (scenario, id) in [
            ("stale snapshot", interface.id),
            ("missing interface", DpaInterfaceId::nil()),
        ] {
            let mut txn = pool.txn_begin().await?;
            assert_eq!(
                try_update_network_config(
                    &mut txn,
                    &id,
                    old_version,
                    &DpaInterfaceNetworkConfig::default(),
                )
                .await?,
                ConditionalWrite::NotApplied(DpaNetworkConfigNotCurrent),
                "{scenario}"
            );
            txn.commit().await?;
        }

        let persisted = super::find_by_ids(&pool, &[interface.id], false)
            .await?
            .pop()
            .expect("DPA interface exists");
        assert_eq!(persisted.network_config.value, desired);
        assert_eq!(
            persisted.network_config.version.version_nr(),
            old_version.version_nr() + 1
        );
        Ok(())
    }

    /// `overlay_ip` serves two owners. On an Astra card it holds the host address
    /// Weave hands the tenancy, so it is writable only while the card is assigned
    /// and is dropped on the way out. On an SVPC card DHCP owns it, so neither
    /// the Astra writer nor a state transition may disturb it.
    #[crate::sqlx_test]
    async fn astra_overlay_ip_is_held_only_while_the_interface_is_assigned(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        async fn stored_overlay_ip(
            pool: &sqlx::PgPool,
            id: DpaInterfaceId,
        ) -> Result<Option<IpAddr>, Box<dyn std::error::Error>> {
            Ok(super::find_by_ids(pool, &[id], false)
                .await?
                .pop()
                .expect("DPA interface exists")
                .overlay_ip)
        }

        let mut txn = pool.txn_begin().await?;
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
        let interface = super::persist(
            NewDpaInterface {
                machine_id,
                mac_address: "00:11:22:33:44:55".parse()?,
                device_type: "ConnectX9".to_string(),
                pci_name: "0000:cc:00.0".to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Astra,
                interface_name: None,
            },
            &mut txn,
        )
        .await?;
        let svpc = super::persist(
            NewDpaInterface {
                machine_id,
                mac_address: "00:11:22:33:44:66".parse()?,
                device_type: "BlueField3".to_string(),
                pci_name: "0000:dd:00.0".to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Svpc,
                interface_name: None,
            },
            &mut txn,
        )
        .await?;
        txn.commit().await?;

        let host_ipv4 = IpAddr::from_str("192.0.2.10")?;
        let dhcp_overlay_ip = IpAddr::from_str("192.0.2.20")?;

        // A freshly persisted card is `Provisioning`, so the guard rejects the write.
        let mut txn = pool.txn_begin().await?;
        super::update_astra_overlay_ip(&mut txn, interface.id, host_ipv4).await?;
        txn.commit().await?;
        assert_eq!(
            stored_overlay_ip(&pool, interface.id).await?,
            None,
            "a card outside Assigned must not record a tenancy address"
        );

        // Stand in for DHCP, the SVPC owner of this column.
        let mut txn = pool.txn_begin().await?;
        super::update_ip(
            DpaInterface {
                overlay_ip: Some(dhcp_overlay_ip),
                ..svpc.clone()
            },
            false,
            &mut txn,
        )
        .await?;
        super::update_astra_overlay_ip(&mut txn, svpc.id, host_ipv4).await?;
        txn.commit().await?;
        assert_eq!(
            stored_overlay_ip(&pool, svpc.id).await?,
            Some(dhcp_overlay_ip),
            "the Astra writer must not reach an SVPC card's DHCP address"
        );

        let assigned_version = interface.controller_state.version.increment();
        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            super::try_update_controller_state(
                &mut txn,
                interface.id,
                interface.controller_state.version,
                assigned_version,
                &DpaInterfaceControllerState::Assigned,
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        super::update_astra_overlay_ip(&mut txn, interface.id, host_ipv4).await?;
        txn.commit().await?;
        assert_eq!(
            stored_overlay_ip(&pool, interface.id).await?,
            Some(host_ipv4),
            "an assigned card records the address Weave handed out"
        );

        let mut txn = pool.txn_begin().await?;
        for (id, from) in [
            (interface.id, assigned_version),
            (svpc.id, svpc.controller_state.version),
        ] {
            assert_eq!(
                super::try_update_controller_state(
                    &mut txn,
                    id,
                    from,
                    from.increment(),
                    &DpaInterfaceControllerState::Ready,
                )
                .await?,
                ConditionalWrite::Applied(())
            );
        }
        txn.commit().await?;
        assert_eq!(
            stored_overlay_ip(&pool, interface.id).await?,
            None,
            "returning to Ready retires the tenancy along with its address"
        );
        assert_eq!(
            stored_overlay_ip(&pool, svpc.id).await?,
            Some(dhcp_overlay_ip),
            "an SVPC transition must leave the DHCP address in place"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_find_interfaces(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await.unwrap();

        let id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;

        machine::create(&mut txn, None, &id, ManagedHostState::Ready, None, 2).await?;

        let new_intf = NewDpaInterface {
            mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
            machine_id: id,
            device_type: "Bluefield 3".to_string(),
            pci_name: "5e:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        };

        let intf = crate::dpa_interface::persist(new_intf, &mut txn).await?;

        let ids = crate::dpa_interface::find_ids(txn.as_mut()).await?;

        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0], intf.id);

        let db_intf = crate::dpa_interface::find_by_ids(txn.as_mut(), &[ids[0]], false).await?;

        assert_eq!(db_intf.len(), 1);
        assert_eq!(db_intf[0].id, intf.id);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn deleting_interface_retains_state_history(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;

        let interface = crate::dpa_interface::persist(
            NewDpaInterface {
                mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
                machine_id,
                device_type: "Bluefield 3".to_string(),
                pci_name: "5e:00.0".to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Svpc,
                interface_name: None,
            },
            &mut txn,
        )
        .await?;
        crate::state_history::persist(
            &mut txn,
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
            &DpaInterfaceControllerState::Provisioning,
            config_version::ConfigVersion::initial(),
        )
        .await?;
        crate::state_history::persist(
            &mut txn,
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
            &DpaInterfaceControllerState::Ready,
            config_version::ConfigVersion::new(2),
        )
        .await?;

        let expected_history = crate::state_history::for_object(
            txn.as_mut(),
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
        )
        .await?;

        let interfaces_with_history =
            crate::dpa_interface::find_by_ids(txn.as_mut(), &[interface.id], true).await?;
        assert_eq!(interfaces_with_history.len(), 1);
        assert_eq!(
            interfaces_with_history[0]
                .history
                .iter()
                .map(|record| record.state.as_str())
                .collect::<Vec<_>>(),
            expected_history
                .iter()
                .map(|record| record.state.as_str())
                .collect::<Vec<_>>(),
            "DPA include-history query should use the shared object_id column and ordering",
        );

        crate::dpa_interface::delete(interface.clone(), &mut txn).await?;

        assert!(
            crate::dpa_interface::find_by_ids(txn.as_mut(), &[interface.id], false)
                .await?
                .is_empty(),
            "DPA interface should be deleted",
        );
        let history = crate::state_history::for_object(
            txn.as_mut(),
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
        )
        .await?;
        assert_eq!(history.len(), 2, "DPA state history should be retained");

        Ok(())
    }

    #[crate::sqlx_test]
    async fn deleting_machine_retains_dpa_interface_state_history(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;

        let interface = crate::dpa_interface::persist(
            NewDpaInterface {
                mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
                machine_id,
                device_type: "Bluefield 3".to_string(),
                pci_name: "5e:00.0".to_string(),
                device_description: None,
                interface_type: DpaInterfaceType::Svpc,
                interface_name: None,
            },
            &mut txn,
        )
        .await?;
        crate::state_history::persist(
            &mut txn,
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
            &DpaInterfaceControllerState::Provisioning,
            config_version::ConfigVersion::initial(),
        )
        .await?;

        machine::force_cleanup(&mut txn, &machine_id).await?;

        assert!(
            crate::dpa_interface::find_by_ids(txn.as_mut(), &[interface.id], false)
                .await?
                .is_empty(),
            "DPA interface should be deleted with its machine",
        );
        let history = crate::state_history::for_object(
            txn.as_mut(),
            crate::state_history::StateHistoryTableId::DpaInterface,
            &interface.id,
        )
        .await?;
        assert_eq!(
            history.len(),
            1,
            "DPA state history should survive machine cleanup",
        );

        Ok(())
    }

    // test_ensure_idempotent verifies that calling ensure() twice with
    // the same (machine_id, mac_address) returns the same DpaInterface
    // both times without error, ensuring that ensure ensures as ensured!
    #[crate::sqlx_test]
    async fn test_ensure_idempotent(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await.unwrap();

        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;

        let new_intf = NewDpaInterface {
            machine_id,
            mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
            device_type: "BlueField3".to_string(),
            pci_name: "01:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        };

        // First call should insert a new interface.
        let first = crate::dpa_interface::ensure(new_intf, &mut txn).await?;
        assert_eq!(first.machine_id, machine_id);
        assert_eq!(
            first.mac_address,
            MacAddress::from_str("00:11:22:33:44:55")?
        );
        assert_eq!(first.pci_name, "01:00.0");

        // Second call with the same (machine_id, mac_address) should
        // return the existing interface, not fail.
        let second_intf = NewDpaInterface {
            machine_id,
            mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
            device_type: "BlueField3".to_string(),
            pci_name: "01:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        };
        let second = crate::dpa_interface::ensure(second_intf, &mut txn).await?;
        assert_eq!(second.id, first.id);
        assert_eq!(second.machine_id, first.machine_id);
        assert_eq!(second.mac_address, first.mac_address);

        Ok(())
    }

    /// `ensure` must preserve established card state when a report cannot
    /// upgrade its locator. Astra inventory also shares this conflict path.
    #[crate::sqlx_test]
    async fn ensure_preserves_state_for_rejected_locator_changes(pool: sqlx::PgPool) {
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")
                .unwrap();
        let mut txn = pool.txn_begin().await.unwrap();
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        for (scenario, mac_tail, interface_type, saved_locator, reported_locator) in [
            (
                "uppercase BDF cannot upgrade MST locator",
                1,
                DpaInterfaceType::Svpc,
                "/dev/mst/mt41692_pciconf0",
                "0000:CC:00.0",
            ),
            (
                "out-of-range function cannot upgrade MST locator",
                2,
                DpaInterfaceType::Svpc,
                "/dev/mst/mt41692_pciconf0",
                "0000:cc:00.8",
            ),
            (
                "SVPC report cannot replace an existing Astra interface",
                3,
                DpaInterfaceType::Astra,
                "0000:cc:00.0",
                "0000:dd:00.0",
            ),
        ] {
            let mut txn = pool.txn_begin().await.unwrap();
            let mut card = super::persist(
                NewDpaInterface {
                    machine_id,
                    mac_address: MacAddress::from([0, 0x11, 0x22, 0x33, 0x44, mac_tail]),
                    device_type: "BlueField3".into(),
                    pci_name: saved_locator.into(),
                    device_description: Some("retained description".into()),
                    interface_type,
                    interface_name: None,
                },
                &mut txn,
            )
            .await
            .unwrap();
            // Non-default values expose an upsert that replaces the row or
            // resets its controller/network versions while changing inventory.
            assert_eq!(
                super::try_update_controller_state(
                    &mut txn,
                    card.id,
                    card.controller_state.version,
                    card.controller_state.version.increment(),
                    &DpaInterfaceControllerState::Assigned,
                )
                .await
                .unwrap(),
                ConditionalWrite::Applied(())
            );
            assert_eq!(
                super::try_update_network_config(
                    &mut txn,
                    &card.id,
                    card.network_config.version,
                    &DpaInterfaceNetworkConfig {
                        use_admin_network: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .unwrap(),
                ConditionalWrite::Applied(card.id)
            );
            card.card_state = Some(CardState {
                lockmode: Some(DpaLockMode::Locked),
                profile: Some("retained-profile".into()),
                profile_synced: Some(true),
                ..Default::default()
            });
            super::update_card_state(&mut txn, card.clone())
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let row_query = "SELECT to_jsonb(dpa_interfaces) FROM dpa_interfaces WHERE id = $1";
            let before: serde_json::Value = sqlx::query_scalar(row_query)
                .bind(card.id)
                .fetch_one(&pool)
                .await
                .unwrap();

            let mut txn = pool.txn_begin().await.unwrap();
            let reported = super::ensure(
                NewDpaInterface {
                    machine_id,
                    mac_address: card.mac_address,
                    device_type: "SuperNIC".into(),
                    pci_name: reported_locator.into(),
                    device_description: Some("replacement description".into()),
                    interface_type: DpaInterfaceType::Svpc,
                    interface_name: None,
                },
                &mut txn,
            )
            .await
            .unwrap();
            assert_eq!(reported.id, card.id, "{scenario}");
            assert_eq!(reported.pci_name, saved_locator, "{scenario}");
            assert_eq!(reported.interface_type, interface_type, "{scenario}");
            txn.commit().await.unwrap();

            // Reload the whole row so an ignored conflicting report cannot
            // silently change any saved state or version alongside the locator.
            let after: serde_json::Value = sqlx::query_scalar(row_query)
                .bind(card.id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(after, before, "{scenario}");
        }
    }

    // test_device_info_roundtrip is a super basic test that inserts
    // a new DPA + corresponding MlxDeviceInfo (as a JSONB blob) into
    // the database, and makes sure it gets read back out successfully.
    // Since this drives things like doing firmware updates, it seemed
    // like a nice test to have.
    #[crate::sqlx_test]
    async fn test_device_info_roundtrip(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await.unwrap();

        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")?;
        machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;

        let pci_name = "01:00.0";
        let new_intf = NewDpaInterface {
            machine_id,
            mac_address: MacAddress::from_str("00:11:22:33:44:55")?,
            device_type: "BlueField3".to_string(),
            pci_name: pci_name.to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        };

        crate::dpa_interface::persist(new_intf, &mut txn).await?;

        // Verify device_info starts as None, because in this case,
        // one hasn't been reported yet (and also allows for backwards
        // compatibility checks from before this existed).
        let dpa_search_config = DpaSearchConfig {
            only_svpc: true,
            only_astra: false,
        };
        let intfs =
            crate::dpa_interface::find_by_machine_id(txn.as_mut(), machine_id, dpa_search_config)
                .await?;
        assert_eq!(intfs.len(), 1);
        assert!(intfs[0].device_info.is_none());
        assert!(intfs[0].device_info_ts.is_none());

        // Store a device info report.
        let device_info = MlxDeviceInfo {
            pci_name: pci_name.to_string(),
            device_type: "BlueField3".to_string(),
            psid: Some("MT_0000001069".to_string()),
            device_description: Some(
                "Nvidia BlueField-3 B3140H E-series HHHL SuperNIC".to_string(),
            ),
            part_number: Some("900-9D3D4-00EN-HA0".to_string()),
            fw_version_running: None,
            fw_version_current: Some("32.43.1014".to_string()),
            pxe_version_current: None,
            uefi_version_current: None,
            uefi_version_virtio_blk_current: None,
            uefi_version_virtio_net_current: None,
            base_mac: Some(MacAddress::from_str("00:11:22:33:44:55")?),
            base_guid: None,
            status: Some("OK".to_string()),
        };

        crate::dpa_interface::update_device_info(txn.as_mut(), machine_id, pci_name, &device_info)
            .await?;

        // Read back and verify everything we put into
        // the database came back as we originally put it.
        let dpa_search_config = DpaSearchConfig {
            only_svpc: true,
            only_astra: false,
        };
        let intfs =
            crate::dpa_interface::find_by_machine_id(txn.as_mut(), machine_id, dpa_search_config)
                .await?;
        assert_eq!(intfs.len(), 1);

        let info = intfs[0]
            .device_info
            .as_ref()
            .expect("device_info should be set");
        assert_eq!(info.part_number.as_deref(), Some("900-9D3D4-00EN-HA0"));
        assert_eq!(info.psid.as_deref(), Some("MT_0000001069"));
        assert_eq!(info.fw_version_current.as_deref(), Some("32.43.1014"));
        assert_eq!(info.pci_name, pci_name);
        assert_eq!(
            info.base_mac,
            Some(MacAddress::from_str("00:11:22:33:44:55")?)
        );
        assert!(intfs[0].device_info_ts.is_some());

        Ok(())
    }
}
