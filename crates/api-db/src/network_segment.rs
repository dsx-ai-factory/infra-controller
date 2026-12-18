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

use carbide_uuid::DbTable;
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use config_version::ConfigVersion;
use futures::StreamExt;
use ipnetwork::IpNetwork;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::network_prefix::{NetworkPrefix, NewNetworkPrefix};
use model::network_segment::{
    NetworkDefinition, NetworkSegment, NetworkSegmentControllerState, NetworkSegmentSearchConfig,
    NetworkSegmentType, NewNetworkSegment,
};
use sqlx::PgConnection;

use crate::config_drift::{ConfigDefinitionDrifted, ConfigDriftKind, ConfigResourceKind};
use crate::db_read::{AsDbReader, DbReader};
use crate::instance_address::UsedOverlayNetworkIpResolver;
use crate::ip_allocator::{IpAllocator, UsedIpResolver};
use crate::machine_interface::{UsedAdminNetworkIpResolver, num_free_host_addresses};
use crate::{
    ColumnInfo, ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult,
    FilterableQueryBuilder, ObjectColumnFilter,
};

#[cfg(test)]
mod test_explicit_columns;

#[derive(Copy, Clone)]
pub struct IdColumn;
impl ColumnInfo<'_> for IdColumn {
    type TableType = NetworkSegment;
    type ColumnType = NetworkSegmentId;

    fn column_name(&self) -> &'static str {
        "id"
    }
}

#[derive(Copy, Clone)]
pub struct VpcColumn;
impl ColumnInfo<'_> for VpcColumn {
    type TableType = NetworkSegment;
    type ColumnType = VpcId;

    fn column_name(&self) -> &'static str {
        "vpc_id"
    }
}

macro_rules! network_segment_snapshot_query {
    () => {
        r#"
     SELECT
        ns.id, ns.name, ns.subdomain_id, ns.vpc_id, ns.mtu, ns.version,
        ns.controller_state, ns.controller_state_version, ns.controller_state_outcome,
        ns.vlan_id, ns.vni_id, ns.network_segment_type, ns.can_stretch,
        ns.allocation_strategy, ns.infer_slaac_eui64_addresses,
        ns.created, ns.updated, ns.deleted,
        COALESCE(prefixes_agg.json, '[]'::json) AS prefixes
     FROM network_segments ns
     LEFT JOIN LATERAL (
        SELECT np.segment_id,
            json_agg(np.*) AS json
        FROM network_prefixes np
        WHERE np.segment_id = ns.id
        GROUP BY np.segment_id
     ) AS prefixes_agg ON true
"#
    };
}

macro_rules! network_segment_snapshot_with_history_query {
    () => {
        r#"
     SELECT
        ns.id, ns.name, ns.subdomain_id, ns.vpc_id, ns.mtu, ns.version,
        ns.controller_state, ns.controller_state_version, ns.controller_state_outcome,
        ns.vlan_id, ns.vni_id, ns.network_segment_type, ns.can_stretch,
        ns.allocation_strategy, ns.infer_slaac_eui64_addresses,
        ns.created, ns.updated, ns.deleted,
        COALESCE(prefixes_agg.json, '[]'::json) AS prefixes,
        COALESCE(history_agg.json, '[]'::json) AS history
     FROM network_segments ns
     LEFT JOIN LATERAL (
        SELECT np.segment_id,
            json_agg(np.*) AS json
        FROM network_prefixes np
        WHERE np.segment_id = ns.id
        GROUP BY np.segment_id
     ) AS prefixes_agg ON true
     LEFT JOIN LATERAL (
        SELECT h.object_id,
            json_agg(json_build_object('segment_id', h.object_id, 'state', h.state::text, 'state_version', h.state_version, 'timestamp', h."timestamp")) AS json
        FROM network_segment_state_history h
        WHERE h.object_id = ns.id::text
        GROUP BY h.object_id
     ) AS history_agg ON true
"#
    };
}

pub async fn persist(
    value: NewNetworkSegment,
    txn: &mut PgConnection,
    initial_state: NetworkSegmentControllerState,
) -> Result<NetworkSegment, DatabaseError> {
    let version = ConfigVersion::initial();

    let query = "INSERT INTO network_segments (
                id,
                name,
                subdomain_id,
                vpc_id,
                mtu,
                version,
                controller_state_version,
                controller_state,
                vlan_id,
                vni_id,
                network_segment_type,
                can_stretch,
                allocation_strategy,
                infer_slaac_eui64_addresses)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            RETURNING id";
    let segment_id: NetworkSegmentId = sqlx::query_as(query)
        .bind(value.id)
        .bind(&value.name)
        .bind(value.subdomain_id)
        .bind(value.vpc_id)
        .bind(value.mtu)
        .bind(version)
        .bind(version)
        .bind(sqlx::types::Json(&initial_state))
        .bind(value.vlan_id)
        .bind(value.vni)
        .bind(value.segment_type)
        .bind(value.can_stretch)
        .bind(value.allocation_strategy)
        .bind(value.infer_slaac_eui64_addresses)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    crate::network_prefix::create_for(txn, &segment_id, &value.prefixes, None).await?;
    crate::state_history::persist(
        txn,
        crate::state_history::StateHistoryTableId::NetworkSegment,
        &segment_id,
        &initial_state,
        version,
    )
    .await?;

    find_by(
        txn,
        ObjectColumnFilter::One(IdColumn, &segment_id),
        Default::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| {
        DatabaseError::new(
            "finding just-created network segment",
            sqlx::Error::RowNotFound,
        )
    })
}

pub async fn for_vpc(
    txn: impl DbReader<'_>,
    vpc_id: VpcId,
) -> Result<Vec<NetworkSegment>, DatabaseError> {
    static QUERY: &str = concat!(
        network_segment_snapshot_query!(),
        " WHERE ns.vpc_id=$1::uuid"
    );
    let results: Vec<NetworkSegment> = {
        sqlx::query_as(QUERY)
            .bind(vpc_id)
            .fetch_all(txn)
            .await
            .map_err(|e| DatabaseError::query(QUERY, e))?
    };

    Ok(results)
}

/// Returns the segment matched by a DHCP relay address.
///
/// Exact DHCPv6 link-address matches win over prefix containment, matching the
/// candidate ordering used by `for_relay_all`.
pub async fn for_relay(
    conn: impl DbReader<'_>,
    relay: IpAddr,
) -> DatabaseResult<Option<NetworkSegment>> {
    let mut results = for_relay_all(conn, std::slice::from_ref(&relay)).await?;

    match results.len() {
        0 | 1 => Ok(results.pop()),
        _ => {
            // DHCPv6 link-address equality is unique and more specific than
            // prefix containment, so it resolves the otherwise ambiguous match.
            results
                .into_iter()
                .find(|segment| {
                    segment
                        .prefixes
                        .iter()
                        .any(|prefix| prefix.dhcpv6_link_address == Some(relay))
                })
                .map(Some)
                .ok_or_else(|| {
                    DatabaseError::internal(format!(
                        "Multiple network segments defined for relay address {relay}"
                    ))
                })
        }
    }
}

/// Pin the resolved provisioning segment and its prefix configuration through allocation.
pub async fn lock_duid_allocation_prefix(
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
    link: IpAddr,
) -> DatabaseResult<Option<NetworkPrefix>> {
    crate::machine_interface::lock_network_segments_exclusive(txn.as_mut(), &[segment.id]).await?;
    let query = format!(
        "SELECT {} FROM {} JOIN network_segments ns ON ns.id = np.segment_id
         WHERE ns.id = $1 AND ns.version = $2 AND ns.name = $3 AND ns.deleted IS NULL
           AND ns.network_segment_type = $5 AND ns.allocation_strategy = 'dynamic'
           AND (np.dhcpv6_link_address = $4 OR $4::inet <<= np.prefix) AND family(np.prefix) = 6
         FOR SHARE OF ns, np",
        NetworkPrefix::db_aliased_columns(),
        NetworkPrefix::db_aliased_table()
    );
    let mut prefixes: Vec<NetworkPrefix> = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(segment.id)
        .bind(segment.version)
        .bind(&segment.config.name)
        .bind(link)
        .bind(segment.config.segment_type)
        .fetch_all(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(&query, error))?;
    if prefixes.iter().any(|p| p.dhcpv6_link_address == Some(link)) {
        prefixes.retain(|p| p.dhcpv6_link_address == Some(link));
    }
    Ok(if prefixes.len() == 1 {
        prefixes.pop()
    } else {
        None
    })
}

/// Returns the segment whose managed prefix contains `address`.
///
/// This intentionally ignores `dhcpv6_link_address`: that field is DHCP relay
/// routing context and may be outside the segment prefix.
pub async fn for_prefix_containing_address(
    conn: impl DbReader<'_>,
    address: IpAddr,
) -> DatabaseResult<Option<NetworkSegment>> {
    static QUERY: &str = concat!(
        network_segment_snapshot_query!(),
        r#"
                WHERE EXISTS (
                    SELECT 1
                    FROM network_prefixes
                    WHERE network_prefixes.segment_id = ns.id
                    -- Static address ownership uses managed prefix containment only.
                    AND $1::inet <<= network_prefixes.prefix
                )
                ORDER BY ns.id"#,
    );
    let mut results: Vec<NetworkSegment> = sqlx::query_as(QUERY)
        .bind(IpNetwork::from(address))
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;

    match results.len() {
        0 | 1 => Ok(results.pop()),
        _ => Err(DatabaseError::internal(format!(
            "Multiple network segments contain address {address}"
        ))),
    }
}

/// Resolve the managed segment whose configured prefix contains a static
/// address.
///
/// Unlike [`for_static_address`], this never falls back to
/// `static-assignments`. ExpectedInterface declarations using an explicit
/// allocation policy or a DPU role use this stricter lookup.
pub async fn for_managed_static_address(
    conn: impl DbReader<'_>,
    address: IpAddr,
    expected_segment_type: Option<NetworkSegmentType>,
) -> DatabaseResult<NetworkSegment> {
    let segment = for_prefix_containing_address(conn, address)
        .await?
        .ok_or_else(|| {
            DatabaseError::InvalidArgument(match expected_segment_type {
                Some(expected_segment_type) => format!(
                    "fixed IP {address} is not within a configured {expected_segment_type} network segment",
                ),
                None => {
                    format!("fixed IP {address} is not within a configured network segment")
                }
            })
        })?;

    if let Some(expected_segment_type) = expected_segment_type
        && segment.config.segment_type != expected_segment_type
    {
        return Err(DatabaseError::InvalidArgument(format!(
            "fixed IP {address} belongs to {} network segment {}, not the expected {expected_segment_type} segment type",
            segment.config.segment_type, segment.config.name,
        )));
    }

    Ok(segment)
}

/// Resolves the segment that owns a configured static address.
///
/// Only an address outside all managed prefixes falls back to `static-assignments`.
/// Both lookups use the supplied reader; a pool reader does not give them a shared snapshot.
pub async fn for_static_address<DB: AsDbReader>(
    conn: &mut DB,
    address: IpAddr,
) -> DatabaseResult<NetworkSegment> {
    match for_prefix_containing_address(conn.as_db_reader(), address).await? {
        Some(segment) => Ok(segment),
        None => static_assignments(conn.as_db_reader()).await,
    }
}

// A physical SVI and AssignStaticAddress can see different segments before a
// new prefix commits. Both hold this exact IP key through the ownership write.
fn physical_address_lock_key(address: IpAddr) -> String {
    format!("physical_address.{address}")
}

async fn try_lock_physical_address(
    txn: &mut crate::Transaction<'_>,
    address: IpAddr,
) -> DatabaseResult<bool> {
    let query = "SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))";
    sqlx::query_scalar(query)
        .bind(physical_address_lock_key(address))
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Order a manual assignment against a physical SVI using the same IP. Take
/// this lock before resolving the segment or locking the interface. Read the
/// prefix in a subsequent READ COMMITTED statement to see an SVI that committed
/// during the wait. Startup backfill can also wait here without other locks.
/// The server bounds a contended lock wait to two minutes or a shorter site
/// timeout; the rest of the transaction keeps its original timeout.
pub async fn lock_static_assignment_address(
    txn: &mut crate::Transaction<'_>,
    address: IpAddr,
) -> DatabaseResult<()> {
    if try_lock_physical_address(txn, address).await? {
        return Ok(());
    }
    // Match the bundled PostgreSQL lock timeout even when an external
    // database leaves it disabled. Only a contended claim needs the cap.
    wait_for_physical_address(txn, address, 120_000).await
}

async fn wait_for_physical_address(
    txn: &mut crate::Transaction<'_>,
    address: IpAddr,
    max_wait_ms: i32,
) -> DatabaseResult<()> {
    let query = "SELECT setting, set_config('lock_timeout',
                     LEAST(NULLIF(setting::int, 0), $1)::text, true)
                 FROM pg_settings WHERE name = 'lock_timeout'";
    let (prior_timeout, _): (String, String) = sqlx::query_as(query)
        .bind(max_wait_ms)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    let query = "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))";
    sqlx::query(query)
        .bind(physical_address_lock_key(address))
        .execute(txn.as_mut())
        .await
        .map_err(|error| {
            let error = DatabaseError::query(query, error);
            if error.is_lock_not_available() {
                DatabaseError::FailedPrecondition(format!(
                    "timed out waiting for physical address {address}; retry the assignment"
                ))
            } else {
                error
            }
        })?;
    let query = "SELECT set_config('lock_timeout', $1, true)";
    sqlx::query(query)
        .bind(prior_timeout)
        .execute(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Returns all network segments that contain at least one relay/gateway IP.
pub async fn for_relay_all(
    conn: impl DbReader<'_>,
    relays: &[IpAddr],
) -> DatabaseResult<Vec<NetworkSegment>> {
    static QUERY: &str = concat!(
        network_segment_snapshot_query!(),
        r#"
                WHERE EXISTS (
                    SELECT 1
                    FROM network_prefixes
                    WHERE network_prefixes.segment_id = ns.id
                    AND (
                        -- Relay candidates match either normal prefix containment...
                        EXISTS (
                            SELECT 1 FROM unnest($1::inet[]) AS ip
                            WHERE ip <<= network_prefixes.prefix
                        )
                        -- ...or exact DHCPv6 link-address metadata.
                        OR network_prefixes.dhcpv6_link_address = ANY($1::inet[])
                    )
                )
                -- Exact DHCPv6 link-address matches sort first so callers see
                -- the authoritative segment before prefix fallback candidates.
                ORDER BY EXISTS (
                    SELECT 1
                    FROM network_prefixes
                    WHERE network_prefixes.segment_id = ns.id
                    AND network_prefixes.dhcpv6_link_address = ANY($1::inet[])
                ) DESC,
                ns.id"#,
    );
    let results = sqlx::query_as(QUERY)
        .bind(
            relays
                .iter()
                .map(|v| IpNetwork::from(v.to_owned()))
                .collect::<Vec<IpNetwork>>(),
        )
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;

    Ok(results)
}

/// Accepts a set of relay/gateway IPs and a segment type and returns
/// all network segments that match.
pub async fn for_segment_type_all(
    conn: impl DbReader<'_>,
    relays: &[IpAddr],
    segment_type: NetworkSegmentType,
) -> DatabaseResult<Vec<NetworkSegment>> {
    static QUERY: &str = concat!(
        network_segment_snapshot_query!(),
        r#"
                WHERE EXISTS (
                    SELECT 1
                    FROM network_prefixes
                    WHERE network_prefixes.segment_id = ns.id
                    AND (
                        -- Relay candidates match either normal prefix containment...
                        EXISTS (
                            SELECT 1 FROM unnest($1::inet[]) AS ip
                            WHERE ip <<= network_prefixes.prefix
                        )
                        -- ...or exact DHCPv6 link-address metadata.
                        OR network_prefixes.dhcpv6_link_address = ANY($1::inet[])
                    )
                )
                -- Apply requested segment-type narrowing after relay ownership matching.
                AND $2 = ns.network_segment_type
                -- Exact DHCPv6 link-address matches sort first so callers see
                -- the authoritative segment before prefix fallback candidates.
                ORDER BY EXISTS (
                    SELECT 1
                    FROM network_prefixes
                    WHERE network_prefixes.segment_id = ns.id
                    AND network_prefixes.dhcpv6_link_address = ANY($1::inet[])
                ) DESC,
                ns.id"#,
    );

    let results = sqlx::query_as(QUERY)
        .bind(
            relays
                .iter()
                .map(|v| IpNetwork::from(v.to_owned()))
                .collect::<Vec<IpNetwork>>(),
        )
        .bind(segment_type)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::new(QUERY, e))?;

    Ok(results)
}

/// Retrieves the IDs of all network segments.
/// If `segment_type` is specified, only IDs of segments that match the specific type are returned.
pub async fn list_segment_ids(
    conn: impl DbReader<'_>,
    segment_type: Option<NetworkSegmentType>,
) -> Result<Vec<NetworkSegmentId>, DatabaseError> {
    let (query, mut segment_id_stream) = if let Some(segment_type) = segment_type {
        let query = "SELECT id FROM network_segments where network_segment_type=$1";
        let stream = sqlx::query_as(query).bind(segment_type).fetch(conn);
        (query, stream)
    } else {
        let query = "SELECT id FROM network_segments";
        let stream = sqlx::query_as(query).fetch(conn);
        (query, stream)
    };

    let mut results = Vec::new();
    while let Some(maybe_id) = segment_id_stream.next().await {
        let id = maybe_id.map_err(|e| DatabaseError::query(query, e))?;
        results.push(id);
    }

    Ok(results)
}
/// Fetch the stored definition for a single network, or `None` if never seeded.
pub async fn stored_def(
    txn: impl DbReader<'_>,
    name: &str,
) -> Result<Option<NetworkDefinition>, DatabaseError> {
    Ok(stored_def_with_segment_id(txn, name)
        .await?
        .map(|(_, definition)| definition))
}

/// Read the saved identity without locking the potentially draining segment.
pub async fn stored_def_with_segment_id(
    txn: impl DbReader<'_>,
    name: &str,
) -> Result<Option<(NetworkSegmentId, NetworkDefinition)>, DatabaseError> {
    let query = "SELECT segment_id, definition FROM network_def WHERE name = $1";
    let row: Option<(NetworkSegmentId, sqlx::types::Json<NetworkDefinition>)> =
        sqlx::query_as(query)
            .bind(name)
            .fetch_optional(txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
    Ok(row.map(|(id, definition)| (id, definition.0)))
}

/// Fetch every stored network definition as a `HashMap<name, def>`.
pub async fn all_stored_defs(
    txn: impl DbReader<'_>,
) -> Result<HashMap<String, NetworkDefinition>, DatabaseError> {
    let query = "SELECT name, definition FROM network_def";
    let rows: Vec<(String, sqlx::types::Json<NetworkDefinition>)> = sqlx::query_as(query)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(rows
        .into_iter()
        .map(|(name, json)| (name, json.0))
        .collect())
}

/// A named VPC and the existing segments that must match their TOML before it can be used.
#[derive(Debug, sqlx::FromRow)]
pub struct ConfiguredAdminVpc {
    /// The VPC named by the eligible Admin declarations.
    pub name: String,
    /// These live segments have no saved network definition yet.
    pub unsaved_segments: Vec<NetworkSegmentId>,
    /// An implicit sibling must wait if only a draining declaration names a missing VPC.
    pub wait_for_replacement: bool,
}

/// Choose the VPC named by Admin segments that need an attachment or adoption.
/// If an implicit segment needs a VPC and every match for a named segment is
/// draining, its replacement's TOML target can supply that first VPC. Live
/// declarations and live attachments keep precedence. Startup checks any
/// retiring attachments before it commits to the chosen VPC.
pub async fn configured_admin_vpc(
    conn: impl DbReader<'_>,
    networks: &HashMap<String, NetworkDefinition>,
) -> DatabaseResult<Option<ConfiguredAdminVpc>> {
    let (names, targets): (Vec<_>, Vec<_>) = networks
        .iter()
        .filter(|(_, def)| NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin)
        .map(|(name, def)| (name.as_str(), def.vpc_name.as_deref()))
        .unzip();
    if names.is_empty() {
        return Ok(None);
    }
    let query = "WITH candidates AS (
        SELECT cfg.vpc_name AS replacement_target, ns.id, ns.deleted, ns.network_segment_type,
               ns.vpc_id, nd.segment_id AS saved_id,
               count(ns.id) OVER by_name AS matches,
               count(ns.id) FILTER (WHERE ns.deleted IS NULL) OVER by_name AS live_matches,
               CASE WHEN nd.segment_id IS NULL THEN cfg.vpc_name
                    ELSE nd.definition->>'vpc_name' END AS target
        FROM unnest($1::text[], $2::text[]) AS cfg(name, vpc_name)
        LEFT JOIN network_segments ns ON ns.name = cfg.name
        LEFT JOIN network_def nd ON nd.name = cfg.name
        WINDOW by_name AS (PARTITION BY cfg.name)
    ), eligible AS (
        SELECT target, vpc_id, CASE WHEN saved_id IS NULL THEN id END AS unsaved_id
        FROM candidates WHERE
            (matches = 0 AND saved_id IS NULL) OR
            (matches = 1 AND deleted IS NULL AND network_segment_type = 'admin'
             AND (saved_id IS NULL OR saved_id = id))
    ), named_targets AS (
        SELECT target, unsaved_id FROM eligible
        WHERE target IS NOT NULL AND (vpc_id IS NULL OR unsaved_id IS NOT NULL)
    ), choices AS (
        SELECT target, unsaved_id, false AS wait_for_replacement FROM named_targets
        UNION ALL
        -- A named replacement can guide an implicit sibling while every old match
        -- drains, provided no eligible declaration or live attachment disagrees.
        SELECT replacement_target AS target, NULL AS unsaved_id,
               NOT EXISTS (SELECT 1 FROM vpcs v WHERE v.name = c.replacement_target)
        FROM candidates c
        WHERE matches > 0 AND live_matches = 0 AND replacement_target IS NOT NULL
          AND (saved_id IS NULL OR saved_id = id)
          AND NOT EXISTS (SELECT 1 FROM named_targets)
          AND EXISTS (SELECT 1 FROM eligible WHERE target IS NULL)
          AND NOT EXISTS (
              SELECT 1 FROM network_segments ns JOIN vpcs v ON v.id = ns.vpc_id
              WHERE ns.network_segment_type = 'admin' AND ns.deleted IS NULL
                AND v.name IS DISTINCT FROM c.replacement_target
          )
    )
    SELECT target AS name,
           array_remove(array_agg(unsaved_id), NULL) AS unsaved_segments,
           bool_or(wait_for_replacement) AS wait_for_replacement
    FROM choices GROUP BY target ORDER BY target";
    let mut targets: Vec<ConfiguredAdminVpc> = sqlx::query_as(query)
        .bind(names)
        .bind(targets)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    if targets.len() > 1 {
        return Err(DatabaseError::InvalidArgument(format!(
            "configured admin segments reference multiple VPCs: {}",
            targets
                .iter()
                .map(|vpc| vpc.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(targets.pop())
}

/// Return VPC names that global startup still has to leave available for configured Admin segments.
/// A live saved segment has finished Integrated seeding even if global startup must attach it.
/// Independent seeding also owns that attachment, so its saved target counts until it succeeds.
pub async fn pending_admin_vpc_names(
    conn: impl DbReader<'_>,
    networks: &HashMap<String, NetworkDefinition>,
    independent_attachment: bool,
) -> DatabaseResult<Vec<String>> {
    let (names, targets): (Vec<_>, Vec<_>) = networks
        .iter()
        .filter(|(_, def)| NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin)
        .map(|(name, def)| (name.as_str(), def.vpc_name.as_deref()))
        .unzip();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    // A retiring snapshot still belongs to the old segment. Its replacement uses the
    // current TOML target. A live snapshot keeps its saved target when TOML changes.
    let query = "SELECT DISTINCT pending.target FROM (
        SELECT CASE WHEN owner.id IS NULL THEN cfg.target ELSE nd.definition->>'vpc_name' END AS target
        FROM unnest($1::text[], $2::text[]) cfg(name, target)
        LEFT JOIN network_def nd ON nd.name = cfg.name
        LEFT JOIN network_segments owner ON owner.id = nd.segment_id AND owner.deleted IS NULL
        WHERE (owner.id IS NULL AND (
            NOT EXISTS (SELECT 1 FROM network_segments s WHERE s.name = cfg.name AND s.deleted IS NULL)
            OR EXISTS (SELECT 1 FROM network_segments s WHERE s.name = cfg.name AND s.deleted IS NOT NULL)
        )) OR ($3 AND owner.network_segment_type = 'admin' AND owner.vpc_id IS NULL)
    ) pending WHERE pending.target IS NOT NULL";
    sqlx::query_scalar(query)
        .bind(names)
        .bind(targets)
        .bind(independent_attachment)
        .fetch_all(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Insert the `NetworkDefinition` snapshot for a network that has never
/// been seeded. Callers must check with `stored_def` / `all_stored_defs`
/// before calling this, and skip the insert when a snapshot is present.
///
/// `segment_id` must reference an existing row in `network_segments`.
pub async fn insert_network_def(
    txn: &mut PgConnection,
    name: &str,
    segment_id: NetworkSegmentId,
    def: &NetworkDefinition,
) -> Result<(), DatabaseError> {
    let query = "INSERT INTO network_def (name, segment_id, definition, seeded_at) \
                 VALUES ($1, $2, $3, NOW())";
    let definition = serde_json::to_value(def).map_err(|e| {
        DatabaseError::InvalidArgument(format!(
            "NetworkDefinition: {def:?} could not be serialized to JSON: {e}"
        ))
    })?;

    sqlx::query(query)
        .bind(name)
        .bind(segment_id)
        .bind(definition)
        .execute(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn segment_exists(conn: impl DbReader<'_>, name: &str) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS(SELECT 1 FROM network_segments WHERE name = $1)";
    sqlx::query_scalar(query)
        .bind(name)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Return whether this ID is in use, including by a segment awaiting deletion.
pub async fn segment_id_exists(
    conn: impl DbReader<'_>,
    id: NetworkSegmentId,
) -> Result<bool, DatabaseError> {
    let query = "SELECT EXISTS(SELECT 1 FROM network_segments WHERE id = $1)";
    sqlx::query_scalar(query)
        .bind(id)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Reconcile declared network definitions against what was previously seeded.
///
///   1. **New** (no snapshot, no segment): returned to the caller for creation.
///      The caller is responsible for creating the segment and writing the
///      snapshot in the same transaction.
///   2. **Backfill** a single live match with no snapshot. If any match is
///      draining, defer the name. Multiple live matches cannot select a new owner.
///   3. **In sync** (snapshot matches declaration): no-op.
///   4. **Drift** (snapshot differs from declaration, segment present):
///      warn and leave both in place. Operator must reconcile by hand.
///
/// Networks that appear in the snapshot table but are no longer declared
/// ("dropped" from `InitialObjectsConfig.networks`) are warned about, but
/// not removed.
///
/// # Returns
///
/// Config-declared networks that have neither a segment row nor a snapshot,
/// in unspecified order. The caller must create the segment and write the
/// snapshot in the same transaction.
/// Drift Events use `instrumentation`; retain its provider until reconciliation finishes.
pub async fn reconcile_network_defs(
    txn: &mut PgConnection,
    declared: &HashMap<String, NetworkDefinition>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<Vec<(String, NetworkDefinition)>, DatabaseError> {
    // Keep the parents of saved declarations alive until the batch commits.
    // One query covers the usual restart. Missing names still need adoption checks.
    let names = declared.keys().collect::<Vec<_>>();
    let query = "SELECT nd.name, nd.definition FROM network_def nd
        JOIN network_segments ns ON ns.id = nd.segment_id
        WHERE nd.name = ANY($1) AND ns.deleted IS NULL
        ORDER BY ns.id FOR KEY SHARE OF ns";
    let rows: Vec<(String, sqlx::types::Json<NetworkDefinition>)> = sqlx::query_as(query)
        .bind(&names)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let stored: HashMap<_, _> = rows.into_iter().collect();
    let mut to_create = Vec::new();
    for (name, def) in declared {
        if let Some(saved) = stored.get(name) {
            diagnose_network_def_drift(name, saved, def, instrumentation);
        } else if reconcile_network_def(txn, name, def, instrumentation).await? {
            to_create.push((name.clone(), def.clone()));
        }
    }
    diagnose_dropped_network_defs(txn, declared, instrumentation).await?;
    Ok(to_create)
}

/// Return whether the configured segment needs creation. Keep its parent row
/// alive while reading or backfilling the snapshot. Draining or ambiguous names
/// defer creation without adopting a row, so startup can reach its controllers.
/// Key-share locks let controllers update live state during this transaction.
pub async fn reconcile_network_def(
    txn: &mut PgConnection,
    name: &str,
    def: &NetworkDefinition,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<bool, DatabaseError> {
    let candidates = find_reconciliation_candidates(txn, name).await?;
    reconcile_network_def_with_candidates(txn, name, def, &candidates, instrumentation).await
}

/// Reuse candidates already inspected under the caller's transaction locks.
pub async fn reconcile_network_def_with_candidates(
    txn: &mut PgConnection,
    name: &str,
    def: &NetworkDefinition,
    candidates: &NetworkDefinitionCandidates,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<bool, DatabaseError> {
    if let Some(stored) = stored_def(&mut *txn, name).await? {
        // A saved identity may still be draining while another row shares its
        // name. Keep its snapshot and let startup reach the deletion controller.
        diagnose_network_def_drift(name, &stored, def, instrumentation);
        return Ok(false);
    }
    if candidates.draining {
        tracing::warn!(
            network_name = name,
            "Configured network is still draining; deferring creation until a later startup"
        );
        return Ok(false);
    }
    match candidates.live.as_slice() {
        [] => Ok(true),
        [segment_id] => {
            reconcile_network_def_for_segment(txn, name, *segment_id, def, instrumentation).await?;
            Ok(false)
        }
        _ => {
            // Names are not unique. Legacy adoption must not guess an identity.
            tracing::warn!(
                network_name = name,
                matching_network_segment_count = candidates.live.len(),
                "Backfill skipped: multiple network_segments share this name; operator must reconcile by hand"
            );
            Ok(false)
        }
    }
}

/// A same-name draining row is not a candidate and must finish deletion before
/// any live sibling can acquire a new configured snapshot.
pub struct NetworkDefinitionCandidates {
    /// Up to two live matches. Two are enough to establish ambiguity.
    pub live: Vec<NetworkSegmentId>,
    /// A same-name segment is waiting for physical deletion.
    pub draining: bool,
}

/// Lock up to two live candidates and inspect draining siblings without locking
/// them. Two live identities are enough to establish an ambiguous name.
pub async fn find_reconciliation_candidates(
    txn: &mut PgConnection,
    name: &str,
) -> Result<NetworkDefinitionCandidates, DatabaseError> {
    let query = "SELECT ARRAY(SELECT id FROM network_segments WHERE name = $1
            AND deleted IS NULL ORDER BY id LIMIT 2 FOR KEY SHARE),
        EXISTS(SELECT 1 FROM network_segments WHERE name = $1 AND deleted IS NOT NULL)";
    let (live, draining): (Vec<NetworkSegmentId>, bool) = sqlx::query_as(query)
        .bind(name)
        .fetch_one(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(NetworkDefinitionCandidates { live, draining })
}

/// Reconcile the exact candidate already locked by the caller. Configuration
/// drift leaves the stored definition intact; a different stored identity must
/// finish deletion before this name can adopt another segment.
pub async fn reconcile_network_def_for_segment(
    txn: &mut PgConnection,
    name: &str,
    segment_id: NetworkSegmentId,
    def: &NetworkDefinition,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<(), DatabaseError> {
    let stored = stored_def_with_segment_id(&mut *txn, name).await?;
    match stored {
        Some((stored_id, _)) if stored_id != segment_id => {
            return Err(DatabaseError::FailedPrecondition(format!(
                "configured network `{name}` snapshot still belongs to another segment"
            )));
        }
        Some((_, stored)) => diagnose_network_def_drift(name, &stored, def, instrumentation),
        None => {
            insert_network_def(txn, name, segment_id, def).await?;
            tracing::info!(
                network_name = name,
                "Backfilled NetworkDefinition snapshot for pre-existing network segment"
            );
        }
    }
    Ok(())
}

fn diagnose_network_def_drift(
    name: &str,
    stored: &NetworkDefinition,
    declared: &NetworkDefinition,
    instrumentation: &carbide_instrument::Instrumentation,
) {
    if stored != declared {
        instrumentation.emit(ConfigDefinitionDrifted {
            resource_kind: ConfigResourceKind::NetworkDefinition,
            drift_kind: ConfigDriftKind::Changed,
            name: name.to_owned(),
            stored: Some(format!("{stored:?}")),
            declared: Some(format!("{declared:?}")),
        });
    }
}

/// `diagnose_dropped_network_defs` reports stored definitions omitted from
/// startup configuration without changing their segment or snapshot.
/// Run once per configured startup pass.
pub async fn diagnose_dropped_network_defs(
    db: impl DbReader<'_>,
    declared: &HashMap<String, NetworkDefinition>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<(), DatabaseError> {
    let query = "SELECT name FROM network_def WHERE NOT (name = ANY($1))";
    let dropped: Vec<String> = sqlx::query_scalar(query)
        .bind(declared.keys().collect::<Vec<_>>())
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    for name in dropped {
        instrumentation.emit(ConfigDefinitionDrifted {
            resource_kind: ConfigResourceKind::NetworkDefinition,
            drift_kind: ConfigDriftKind::Dropped,
            name,
            stored: None,
            declared: None,
        });
    }
    Ok(())
}

pub async fn find_ids(
    txn: impl DbReader<'_>,
    filter: model::network_segment::NetworkSegmentSearchFilter,
) -> Result<Vec<NetworkSegmentId>, DatabaseError> {
    // build query
    let mut builder = sqlx::QueryBuilder::new("SELECT s.id FROM network_segments AS s");
    let mut has_filter = false;
    if let Some(tenant_org_id) = &filter.tenant_org_id {
        builder.push(" JOIN vpcs AS v ON s.vpc_id = v.id WHERE v.organization_id = ");
        builder.push_bind(tenant_org_id);
        has_filter = true;
    }
    if let Some(name) = &filter.name {
        if has_filter {
            builder.push(" AND s.name = ");
        } else {
            builder.push(" WHERE s.name = ");
        }
        builder.push_bind(name);
    }

    let query = builder.build_query_as();
    let ids: Vec<NetworkSegmentId> = query
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::new("network_segment::find_ids", e))?;

    Ok(ids)
}

/// Loads matching segments, with history or per-prefix free-address counts when requested.
/// Each query borrows the supplied reader. With a pool reader, address usage can change
/// between loading the segments and counting their free addresses.
///
/// For example, to look up a static address and read capacity for its segment if it is ready:
///
/// ```rust,no_run
/// use std::net::IpAddr;
///
/// use db::db_read::AsDbReader;
/// use db::{DatabaseResult, ObjectColumnFilter, network_segment};
/// use model::network_segment::{NetworkSegment, NetworkSegmentSearchConfig};
///
/// async fn ready_segment_with_counts(
///     db: &mut impl AsDbReader,
///     address: IpAddr,
/// ) -> DatabaseResult<Option<NetworkSegment>> {
///     let id = network_segment::for_static_address(db, address).await?.id;
///     if !network_segment::are_network_segments_ready(db, &[id]).await? {
///         return Ok(None);
///     }
///     let options = NetworkSegmentSearchConfig {
///         include_num_free_ips: true,
///         ..Default::default()
///     };
///     let filter = ObjectColumnFilter::One(network_segment::IdColumn, &id);
///     Ok(network_segment::find_by(db, filter, options).await?.pop())
/// }
/// ```
pub async fn find_by<'a, C: ColumnInfo<'a, TableType = NetworkSegment>, DB: AsDbReader>(
    conn: &mut DB,
    filter: ObjectColumnFilter<'a, C>,
    search_config: NetworkSegmentSearchConfig,
) -> Result<Vec<NetworkSegment>, DatabaseError> {
    let mut query = FilterableQueryBuilder::new(if search_config.include_history {
        network_segment_snapshot_with_history_query!()
    } else {
        network_segment_snapshot_query!()
    })
    .filter(&filter);

    let mut all_records = query
        .build_query_as()
        .fetch_all(conn.as_db_reader())
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))?;

    if search_config.include_num_free_ips {
        update_num_free_ips_into_prefix_list(conn, &mut all_records).await?;
    }
    Ok(all_records)
}

/// Find network segments attached to a machine through machine_interfaces, optionally of a certain type
pub async fn find_ids_by_machine_id(
    conn: impl DbReader<'_>,
    machine_id: &HostMachineId,
    network_segment_type: Option<NetworkSegmentType>,
) -> Result<Vec<NetworkSegmentId>, DatabaseError> {
    let result = batch_find_ids_by_machine_ids(conn, &[*machine_id], network_segment_type).await?;

    Ok(result.get(machine_id).cloned().unwrap_or_default())
}

/// Batch find network segments attached to multiple machines through machine_interfaces.
/// Returns a HashMap mapping each machine ID to its distinct segment IDs.
pub async fn batch_find_ids_by_machine_ids(
    conn: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
    network_segment_type: Option<NetworkSegmentType>,
) -> Result<HashMap<HostMachineId, Vec<NetworkSegmentId>>, DatabaseError> {
    if machine_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut query = sqlx::QueryBuilder::new(
        r#"SELECT DISTINCT mi.machine_id, ns.id FROM machines m
                LEFT JOIN machine_interfaces mi ON (mi.machine_id = m.id)
                INNER JOIN network_segments ns ON (ns.id = mi.segment_id)
                WHERE mi.machine_id = ANY("#,
    );

    query.push_bind(machine_ids);
    query.push(")");
    query.push(" AND mi.interface_type != 'Bmc'");

    if let Some(network_segment_type) = network_segment_type {
        query
            .push(" AND ns.network_segment_type = ")
            .push_bind(network_segment_type);
    }

    let rows: Vec<(String, NetworkSegmentId)> = query
        .build_query_as()
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query.sql(), e))?;

    let mut result: HashMap<HostMachineId, Vec<NetworkSegmentId>> = HashMap::new();
    for (machine_id_str, segment_id) in rows {
        if let Ok(machine_id) = machine_id_str.parse::<HostMachineId>() {
            result.entry(machine_id).or_default().push(segment_id);
        }
    }

    Ok(result)
}

async fn update_num_free_ips_into_prefix_list<DB: AsDbReader>(
    conn: &mut DB,
    all_records: &mut [NetworkSegment],
) -> Result<(), DatabaseError> {
    for record in all_records.iter_mut().filter(|s| !s.prefixes.is_empty()) {
        // Admin, Underlay, and HostInband capacity follows host address ownership.
        // HostInband instances reuse host NIC addresses; their stored instance
        // prefixes describe the shared subnet, not exclusive allocations.
        if record.config.segment_type != NetworkSegmentType::Tenant {
            let used_ips = UsedAdminNetworkIpResolver {
                segment_id: record.id,
            }
            .used_ips(conn.as_db_reader())
            .await?;
            for prefix in &mut record.prefixes {
                prefix.num_free_ips = Some(num_free_host_addresses(prefix, &used_ips)?);
            }
            continue;
        }

        let mut busy_ips = vec![];
        for prefix in &record.prefixes {
            if let Some(svi_ip) = prefix.svi_ip {
                busy_ips.push(svi_ip);
            }
        }
        // Tenant counts use `instance_addresses.prefix`, which can reserve
        // more than one host address per allocation.
        let allocator = IpAllocator::new(
            conn.as_db_reader(),
            record,
            UsedOverlayNetworkIpResolver {
                segment_id: record.id,
                busy_ips,
            },
            AddressSelectionStrategy::NextAvailableIp,
        )
        .await
        .map_err(|e| {
            DatabaseError::new(
                "IpAllocator.new error",
                sqlx::Error::Io(std::io::Error::other(e.to_string())),
            )
        })?;

        for prefix in &mut record.prefixes {
            prefix.num_free_ips = Some(allocator.num_free(prefix.id).map_err(|e| {
                DatabaseError::new(
                    "IpAllocator.num_free error",
                    sqlx::Error::Io(std::io::Error::other(e.to_string())),
                )
            })?);
        }
    }

    Ok(())
}

/// `try_update_controller_state` writes the network segment state and `new_version`
/// when the version matches `expected_version`.
///
/// A missing segment or changed version returns
/// `NotApplied(ControllerStateNotCurrent)`.
/// `Applied(())` leaves the write in the caller's transaction; database failures
/// remain errors.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    segment_id: NetworkSegmentId,
    expected_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &NetworkSegmentControllerState,
) -> Result<ConditionalWrite<(), ControllerStateNotCurrent>, DatabaseError> {
    let query = "UPDATE network_segments SET controller_state_version=$1, controller_state=$2::json where id=$3::uuid AND controller_state_version=$4 returning id";
    let result = sqlx::query_as::<_, NetworkSegmentId>(query)
        .bind(new_version)
        .bind(sqlx::types::Json(new_state))
        .bind(segment_id)
        .bind(expected_version)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(match result {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    segment_id: NetworkSegmentId,
    outcome: PersistentStateHandlerOutcome,
) -> Result<(), DatabaseError> {
    let query = "UPDATE network_segments SET controller_state_outcome=$1::json WHERE id=$2";
    sqlx::query(query)
        .bind(sqlx::types::Json(outcome))
        .bind(segment_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

pub async fn set_vpc_id_and_can_stretch(
    value: &NetworkSegment,
    txn: &mut PgConnection,
    vpc_id: VpcId,
) -> Result<(), DatabaseError> {
    let query = "UPDATE network_segments SET vpc_id=$1, can_stretch=true WHERE id=$2";
    sqlx::query(query)
        .bind(vpc_id)
        .bind(value.id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Appends a validated prefix and advances its segment's config version and
/// `updated` timestamp. A stale version or deleted row returns
/// `ConcurrentModificationError`; the version-checked update locks the live row
/// against deletion. The savepoint keeps that update and insertion together on
/// failure. The caller holds `lock_checks` and commits reverse DNS in its outer
/// transaction; controller state and the initial network definition are unchanged.
pub async fn add_prefix(
    value: &NetworkSegment,
    prefix: &NewNetworkPrefix,
    txn: &mut PgConnection,
) -> Result<NetworkSegment, DatabaseError> {
    let mut txn = crate::Transaction::begin_inner(txn).await?;
    let query = "UPDATE network_segments SET version=$1, updated=NOW()
                 WHERE id=$2 AND version=$3 AND deleted IS NULL RETURNING id";
    let updated_id: NetworkSegmentId = sqlx::query_as(query)
        .bind(value.version.increment())
        .bind(value.id)
        .bind(value.version)
        .fetch_optional(txn.as_pgconn())
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .ok_or_else(|| {
            DatabaseError::ConcurrentModificationError("network_segment", value.version.to_string())
        })?;
    crate::network_prefix::create_for(
        txn.as_mut(),
        &updated_id,
        std::slice::from_ref(prefix),
        None,
    )
    .await?;
    let segment = find_by(
        &mut txn,
        ObjectColumnFilter::One(IdColumn, &updated_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| {
        DatabaseError::new(
            "finding network segment after adding prefix",
            sqlx::Error::RowNotFound,
        )
    })?;
    txn.commit().await?;
    Ok(segment)
}

pub async fn attach_to_vpc(
    value: &NetworkSegment,
    txn: &mut PgConnection,
    vpc_id: VpcId,
) -> Result<NetworkSegment, DatabaseError> {
    let next_version = value.version.increment();
    let query = "UPDATE network_segments
            SET vpc_id=$1, version=$2, updated=NOW()
            WHERE id=$3 AND version=$4 AND deleted IS NULL
            RETURNING id";
    let updated_id: NetworkSegmentId = sqlx::query_as(query)
        .bind(vpc_id)
        .bind(next_version)
        .bind(value.id)
        .bind(value.version)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => DatabaseError::ConcurrentModificationError(
                "network_segment",
                value.version.to_string(),
            ),
            e => DatabaseError::query(query, e),
        })?;

    find_by(
        txn,
        ObjectColumnFilter::One(IdColumn, &updated_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| {
        DatabaseError::new(
            "finding just-attached network segment",
            sqlx::Error::RowNotFound,
        )
    })
}

pub async fn mark_as_deleted(
    value: &NetworkSegment,
    txn: &mut PgConnection,
) -> DatabaseResult<NetworkSegmentId> {
    // Physical allocation, including ordinary DHCP, must finish before deletion
    // checks whether this segment is empty. Do not wait while an API caller may
    // hold other rows the allocator needs; a contended deletion can be retried
    // without losing a MAC reservation. Tenant allocation keeps its own locking.
    if value.config.segment_type != NetworkSegmentType::Tenant
        && !crate::machine_interface::try_lock_network_segment_exclusive(txn, value.id).await?
    {
        return Err(DatabaseError::FailedPrecondition(format!(
            "network segment {} is allocating addresses; retry deletion",
            value.id,
        )));
    }
    // This check is not strictly necessary here, since the segment state machine
    // will also wait until all allocated addresses have been freed before actually
    // deleting the segment. However it gives the user some early feedback for
    // the commmon case, which allows them to free resources
    let num_machine_interfaces =
        crate::machine_interface::count_by_segment_id(&mut *txn, &value.id).await?;
    if num_machine_interfaces > 0 {
        return DatabaseResult::Err(DatabaseError::NetworkSegmentDelete(
            "Network Segment can't be deleted with associated MachineInterface".to_string(),
        ));
    }
    let num_instance_addresses =
        crate::instance_address::count_by_segment_id(&mut *txn, &value.id).await?;
    if num_instance_addresses > 0 {
        return DatabaseResult::Err(DatabaseError::NetworkSegmentDelete(
            "Network Segment can't be deleted while addresses on the segment are allocated to instances".to_string(),
        ));
    }
    let num_referencing_instances =
        crate::instance::count_network_segment_references(&mut *txn, &value.id).await?;
    if num_referencing_instances > 0 {
        return DatabaseResult::Err(DatabaseError::NetworkSegmentDelete(format!(
            "network segment can't be deleted while referenced by network configurations; referencing instance count: {num_referencing_instances}"
        )));
    }

    let query = "UPDATE network_segments SET updated=NOW(), deleted=NOW() WHERE id=$1 RETURNING id";
    let id = sqlx::query_as(query)
        .bind(value.id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(id)
}

/// Physically deletes a segment after rechecking that no allocations reference it.
///
/// The caller's transaction retains the recheck's table lock through physical
/// deletion, serializing with the allocator's exclusive lock on
/// `instance_addresses`.
pub async fn final_delete(
    segment_id: NetworkSegmentId,
    txn: &mut crate::Transaction<'_>,
) -> Result<NetworkSegmentId, DatabaseError> {
    // Recheck inside the delete transaction. The table lock serializes this
    // read against the allocator's exclusive lock on `instance_addresses`,
    // closing the gap between the controller's drain decision and physical
    // deletion.
    if crate::instance_address::segment_has_allocations(txn.as_mut(), &segment_id).await? {
        return Err(DatabaseError::NetworkSegmentDelete(
            "network segment can't be deleted while allocations still reference it".to_string(),
        ));
    }

    // The FK keeps live DUID leases reserved until clients may safely lose the
    // segment. Physical deletion can complete even if the site disabled DHCPv6.
    crate::machine_interface::clear_expired_duid_leases(txn.as_mut(), segment_id).await?;
    crate::network_prefix::delete_for_segment(segment_id, txn.as_mut()).await?;

    let query = "DELETE FROM network_segments WHERE id=$1::uuid RETURNING id";
    let segment: NetworkSegmentId = sqlx::query_as(query)
        .bind(segment_id)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(segment)
}

pub async fn find_by_name(
    conn: impl DbReader<'_>,
    name: &str,
) -> Result<NetworkSegment, DatabaseError> {
    static QUERY: &str = concat!(network_segment_snapshot_query!(), " WHERE name = $1");
    sqlx::query_as(QUERY)
        .bind(name)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))
}

/// Well-known name for the static assignments "anchor segment",
/// making it extra-obvious that it's a special one.
pub const STATIC_ASSIGNMENTS_SEGMENT_NAME: &str = "static-assignments";

/// Returns the static-assignments anchor segment, used for external
/// static IP assignments that don't fall within any managed network prefix.
pub async fn static_assignments(conn: impl DbReader<'_>) -> Result<NetworkSegment, DatabaseError> {
    find_by_name(conn, STATIC_ASSIGNMENTS_SEGMENT_NAME).await
}

/// An Admin awaiting deletion can still affect which VPC a replacement should use.
pub async fn has_draining_admin_segment(conn: impl DbReader<'_>) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (SELECT 1 FROM network_segments
                 WHERE network_segment_type = 'admin' AND deleted IS NOT NULL)";
    sqlx::query_scalar(query)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Returns all admin network segments.
pub async fn admin(conn: impl DbReader<'_>) -> Result<Vec<NetworkSegment>, DatabaseError> {
    static QUERY: &str = concat!(
        network_segment_snapshot_query!(),
        " WHERE network_segment_type = 'admin' ORDER BY ns.id",
    );
    let segments: Vec<NetworkSegment> = sqlx::query_as(QUERY)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(QUERY, e))?;

    if segments.is_empty() {
        return Err(DatabaseError::query(QUERY, sqlx::Error::RowNotFound));
    }

    Ok(segments)
}

/// Returns `true` if every matching segment is ready, including segments marked for deletion.
/// Missing IDs are ignored, so an empty input or a query that matches no segments returns `true`.
pub async fn are_network_segments_ready<DB: AsDbReader>(
    conn: &mut DB,
    segment_ids: &[NetworkSegmentId],
) -> Result<bool, DatabaseError> {
    let segments = find_by(
        conn,
        ObjectColumnFilter::List(IdColumn, segment_ids),
        NetworkSegmentSearchConfig::default(),
    )
    .await?;

    Ok(!segments
        .iter()
        .any(|x| x.status.controller_state.value != NetworkSegmentControllerState::Ready))
}

/// This function is different from `mark_as_deleted` as no validation is checked here and it
/// takes a list of ids to reduce db handling time.
/// Instance is already deleted immediately before this.
pub async fn mark_as_deleted_no_validation(
    txn: &mut PgConnection,
    network_segment_ids: &[NetworkSegmentId],
) -> DatabaseResult<NetworkSegmentId> {
    let query =
        "UPDATE network_segments SET updated=NOW(), deleted=NOW() WHERE id=ANY($1) RETURNING id";
    let id = sqlx::query_as(query)
        .bind(network_segment_ids)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(id)
}

/// Fill missing SVI addresses for the segment's prefixes and return the first
/// prefix's SVI address. Existing assignments are left unchanged.
///
/// A prefix reserving at least three addresses designates the third as its SVI.
/// On physical networks, the designated address must not belong to an interface
/// or a parked MAC reservation. Other prefixes use the next available address.
/// A conflicting allocation in progress can return a retryable FailedPrecondition.
pub async fn allocate_svi_ip(
    value: &NetworkSegment,
    txn: &mut crate::Transaction<'_>,
) -> Result<IpAddr, DatabaseError> {
    // DHCP holds the same allocator lock through marking or restoration. Check
    // ownership only after obtaining it, so neither write can miss the other.
    // VPC updates may already hold instance rows; waiting here could reverse
    // DHCP's lock order. Existing SVI assignments need no allocation lock.
    let refreshed;
    let value = if value.config.segment_type != NetworkSegmentType::Tenant
        && value.prefixes.iter().any(|prefix| prefix.svi_ip.is_none())
    {
        if !crate::machine_interface::try_lock_network_segment_exclusive(txn.as_mut(), value.id)
            .await?
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "network segment {} is allocating addresses; retry SVI allocation",
                value.id,
            )));
        }
        // The caller can have read its snapshot before another SVI transaction
        // committed. Preserve that assignment instead of selecting a second IP.
        refreshed = find_by(
            txn,
            ObjectColumnFilter::One(IdColumn, &value.id),
            NetworkSegmentSearchConfig::default(),
        )
        .await?
        .pop()
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "network_segment",
            id: value.id.to_string(),
        })?;
        &refreshed
    } else {
        value
    };
    let mut first_svi_ip = None;

    // A tenant prefix with fewer than three reserved addresses falls back to
    // the instance address allocator. Take its table lock before touching any
    // prefix row so this path uses the same lock order as segment deletion,
    // including dual-stack segments whose prefixes reserve different numbers
    // of addresses.
    if value.config.segment_type.is_tenant()
        && value
            .prefixes
            .iter()
            .any(|prefix| prefix.svi_ip.is_none() && prefix.num_reserved < 3)
    {
        crate::instance_address::lock_table_for_allocation(txn.as_mut()).await?;
    }

    for prefix in &value.prefixes {
        if prefix.svi_ip.is_some() {
            if first_svi_ip.is_none() {
                first_svi_ip = prefix.svi_ip;
            }
            continue;
        }

        let svi_ip = if prefix.num_reserved >= 3 {
            let address = prefix.prefix.iter().nth(2).ok_or_else(|| {
                DatabaseError::internal(format!("Prefix {} does not have 3 valid IPs.", prefix.id))
            })?;
            if value.config.segment_type != NetworkSegmentType::Tenant {
                match claim_physical_svi_address(txn, address).await? {
                    SviAddress::Available => {}
                    SviAddress::Assigned => {
                        return Err(DatabaseError::FailedPrecondition(format!(
                            "SVI address {address} in prefix {} belongs to a machine interface or MAC reservation",
                            prefix.prefix
                        )));
                    }
                    SviAddress::Busy => {
                        return Err(DatabaseError::SviAddressBusy(address));
                    }
                }
            }
            address
        } else {
            allocate_svi_from_pool(txn, value, prefix).await?
        };

        crate::network_prefix::set_svi_ip(txn, prefix.id, &svi_ip).await?;

        if first_svi_ip.is_none() {
            first_svi_ip = Some(svi_ip);
        }
    }

    first_svi_ip.ok_or_else(|| DatabaseError::NotFoundError {
        kind: "prefix",
        id: value.id.to_string(),
    })
}

/// An SVI can use a physical IP only after taking its lock and finding no owner.
enum SviAddress {
    Available,
    Assigned,
    Busy,
}

/// A VPC update can already hold rows needed by a manual assignment, so try
/// the address lock without waiting. A separate READ COMMITTED ownership read
/// includes an assignment that finished after the pool was scanned.
async fn claim_physical_svi_address(
    txn: &mut crate::Transaction<'_>,
    address: IpAddr,
) -> DatabaseResult<SviAddress> {
    if !try_lock_physical_address(txn, address).await? {
        return Ok(SviAddress::Busy);
    }
    if crate::machine_interface_address::is_owned(txn.as_mut(), address).await? {
        return Ok(SviAddress::Assigned);
    }
    Ok(SviAddress::Available)
}

/// A physical gateway must skip in-flight static assignments as well as
/// committed owners. Tenant VPCs have independent address spaces.
async fn allocate_svi_from_pool(
    txn: &mut crate::Transaction<'_>,
    segment: &NetworkSegment,
    prefix: &NetworkPrefix,
) -> DatabaseResult<IpAddr> {
    let physical = UsedAdminNetworkIpResolver {
        segment_id: segment.id,
    };
    let used = if segment.config.segment_type.is_tenant() {
        let busy_ips = if segment.config.segment_type == NetworkSegmentType::HostInband {
            physical.used_ips(txn.as_mut()).await?
        } else {
            Vec::new()
        };
        // Keep whole instance allocations; their host IP alone does not cover
        // the other addresses in an FNN subnet.
        UsedOverlayNetworkIpResolver {
            segment_id: segment.id,
            busy_ips,
        }
        .used_prefixes(txn.as_mut())
        .await?
    } else {
        physical.used_prefixes(txn.as_mut()).await?
    };
    let mut busy_address = None;
    for candidate in crate::ip_allocator::svi_candidates(prefix, &used)? {
        let address = candidate?.ip();
        if segment.config.segment_type == NetworkSegmentType::Tenant {
            return Ok(address);
        }
        match claim_physical_svi_address(txn, address).await? {
            SviAddress::Available => return Ok(address),
            SviAddress::Busy => {
                busy_address.get_or_insert(address);
            }
            SviAddress::Assigned => {}
        }
    }
    if let Some(address) = busy_address {
        return Err(DatabaseError::SviAddressBusy(address));
    }
    Err(crate::ip_allocator::DhcpError::PrefixExhausted(prefix.prefix.ip()).into())
}

#[cfg(test)]
mod tests {
    use model::network_prefix::NewNetworkPrefix;
    use model::network_segment::NetworkDefinitionSegmentType;

    use super::*;
    use crate::TransactionVending as _;

    // Insert just enough into `network_segments` to make
    // `segment_exists(name)` return true;
    async fn minimum_segment_data(
        pool: &sqlx::PgPool,
        name: &str,
    ) -> Result<NetworkSegmentId, sqlx::Error> {
        sqlx::query_scalar(
            "INSERT INTO network_segments (name, version) VALUES ($1, 'V1-T0') RETURNING id",
        )
        .bind(name)
        .fetch_one(pool)
        .await
    }

    /// Persists one test segment with a single prefix row.
    async fn persist_test_segment(
        pool: &sqlx::PgPool,
        name: &str,
        prefix: &str,
        gateway: Option<&str>,
        dhcpv6_link_address: Option<&str>,
    ) -> Result<NetworkSegmentId, Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment = NewNetworkSegment {
            id: uuid::Uuid::new_v4().into(),
            name: name.to_string(),
            subdomain_id: None,
            vpc_id: None,
            mtu: 1500,
            prefixes: vec![NewNetworkPrefix {
                prefix: prefix.parse()?,
                gateway: gateway.map(str::parse).transpose()?,
                dhcpv6_link_address: dhcpv6_link_address.map(str::parse).transpose()?,
                num_reserved: 1,
            }],
            vlan_id: None,
            vni: None,
            segment_type: NetworkSegmentType::Admin,
            can_stretch: None,
            allocation_strategy: Default::default(),
            infer_slaac_eui64_addresses: false,
        };
        let segment_id = segment.id;

        persist(segment, &mut txn, NetworkSegmentControllerState::Ready).await?;
        txn.commit().await?;
        Ok(segment_id)
    }

    #[crate::sqlx_test]
    async fn admin_dual_stack_free_counts_follow_host_allocation(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let segment = persist(
            NewNetworkSegment {
                id: uuid::Uuid::new_v4().into(),
                name: "dual-stack-free-counts".to_string(),
                subdomain_id: None,
                vpc_id: None,
                mtu: 1500,
                // Configure IPv6 first so the fixture does not imply an IPv4-first
                // contract. The assertions below find each family explicitly because
                // `json_agg` does not guarantee row order.
                prefixes: vec![
                    NewNetworkPrefix {
                        prefix: "2001:db8::/64".parse()?,
                        gateway: None,
                        dhcpv6_link_address: None,
                        num_reserved: 0,
                    },
                    NewNetworkPrefix {
                        prefix: "192.0.2.0/30".parse()?,
                        gateway: None,
                        dhcpv6_link_address: None,
                        num_reserved: 0,
                    },
                ],
                vlan_id: None,
                vni: None,
                segment_type: NetworkSegmentType::Admin,
                can_stretch: None,
                allocation_strategy: Default::default(),
                infer_slaac_eui64_addresses: false,
            },
            &mut txn,
            NetworkSegmentControllerState::Ready,
        )
        .await?;

        let found_without_counts = find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(IdColumn, &segment.id),
            NetworkSegmentSearchConfig::default(),
        )
        .await?;
        assert_eq!(found_without_counts.len(), 1);
        assert!(
            found_without_counts[0]
                .prefixes
                .iter()
                .all(|prefix| prefix.num_free_ips.is_none())
        );

        let mut found = find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(IdColumn, &segment.id),
            NetworkSegmentSearchConfig {
                include_num_free_ips: true,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(found.len(), 1);
        let found = found.pop().expect("persisted segment should be returned");
        assert_eq!(found.id, segment.id);

        let ipv4 = found
            .prefixes
            .iter()
            .find(|prefix| prefix.prefix.is_ipv4())
            .expect("IPv4 prefix should be returned");
        let ipv6 = found
            .prefixes
            .iter()
            .find(|prefix| prefix.prefix.is_ipv6())
            .expect("IPv6 prefix should be returned");
        assert_eq!(ipv4.num_free_ips, Some(1));
        assert_eq!(ipv6.num_free_ips, Some(u64::MAX as u128 - 1));

        let interface = crate::machine_interface::create(
            txn.as_mut(),
            std::slice::from_ref(&segment),
            &"aa:bb:cc:dd:49:20".parse()?,
            true,
            AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;
        assert_eq!(interface.addresses.len(), 2);
        assert!(interface.addresses.contains(&"192.0.2.2".parse()?));
        txn.commit().await?;

        let mut conn = pool.acquire().await?;
        let found = find_by(
            conn.as_mut(),
            ObjectColumnFilter::One(IdColumn, &segment.id),
            NetworkSegmentSearchConfig {
                include_num_free_ips: true,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].prefixes.len(), 2);
        for prefix in &found[0].prefixes {
            let expected_count = if prefix.prefix.is_ipv4() {
                0
            } else {
                u64::MAX as u128 - 2
            };
            assert_eq!(prefix.num_free_ips, Some(expected_count));
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn narrow_prefix_free_counts_follow_segment_allocation_policy(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (segment_type, expected_count) in [
            (NetworkSegmentType::Admin, 0),
            (NetworkSegmentType::Underlay, 0),
            (NetworkSegmentType::Tenant, 1),
            (NetworkSegmentType::HostInband, 0),
        ] {
            let mut txn = pool.txn_begin().await?;
            let segment = persist(
                NewNetworkSegment {
                    segment_type,
                    ..crate::test_support::network_segment::admin_segment(
                        "narrow-prefix-free-counts",
                        "192.0.2.0/31",
                        "192.0.2.0",
                        0,
                    )
                },
                &mut txn,
                NetworkSegmentControllerState::Ready,
            )
            .await?;
            let found = find_by(
                txn.as_mut(),
                ObjectColumnFilter::One(IdColumn, &segment.id),
                NetworkSegmentSearchConfig {
                    include_num_free_ips: true,
                    ..Default::default()
                },
            )
            .await?;
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].prefixes.len(), 1);
            assert_eq!(
                found[0].prefixes[0].num_free_ips,
                Some(expected_count),
                "{segment_type}"
            );
            txn.rollback().await?;
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn tenant_free_counts_preserve_allocated_prefix_width(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let vpc_id = crate::test_support::vpc::insert_vpc(txn.as_mut(), "tenant-free-counts").await;
        let segment = persist(
            NewNetworkSegment {
                vpc_id: Some(vpc_id),
                segment_type: NetworkSegmentType::Tenant,
                ..crate::test_support::network_segment::admin_segment(
                    "tenant-free-counts",
                    "192.0.2.0/29",
                    "192.0.2.1",
                    1,
                )
            },
            &mut txn,
            NetworkSegmentControllerState::Ready,
        )
        .await?;
        let machine_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(txn.as_mut())
            .await?;
        let instance_id: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO instances (machine_id) VALUES ($1) RETURNING id")
                .bind(machine_id)
                .fetch_one(txn.as_mut())
                .await?;
        sqlx::query(
            "INSERT INTO instance_addresses (instance_id, address, prefix, segment_id, vpc_id) \
             VALUES ($1, '192.0.2.2'::inet, '192.0.2.0/30'::cidr, $2, $3)",
        )
        .bind(instance_id)
        .bind(segment.id)
        .bind(vpc_id)
        .execute(txn.as_mut())
        .await?;

        let found = find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(IdColumn, &segment.id),
            NetworkSegmentSearchConfig {
                include_num_free_ips: true,
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].prefixes.len(), 1);
        // The stored /30 includes the reserved .0 and gateway .1. Only
        // .4 through .6 remain free; .7 is the broadcast address.
        assert_eq!(found[0].prefixes[0].num_free_ips, Some(3));

        Ok(())
    }

    /// External assignments live on this segment even when a new managed
    /// prefix later contains their IP.
    async fn persist_static_assignments_segment(
        txn: &mut crate::Transaction<'_>,
    ) -> DatabaseResult<NetworkSegment> {
        persist(
            NewNetworkSegment {
                name: STATIC_ASSIGNMENTS_SEGMENT_NAME.to_string(),
                subdomain_id: None,
                vpc_id: None,
                mtu: 1500,
                prefixes: vec![NewNetworkPrefix {
                    prefix: "169.254.254.254/32".parse()?,
                    gateway: None,
                    dhcpv6_link_address: None,
                    num_reserved: 1,
                }],
                vlan_id: None,
                vni: None,
                segment_type: NetworkSegmentType::Underlay,
                id: uuid::Uuid::new_v4().into(),
                can_stretch: Some(false),
                allocation_strategy: model::network_segment::AllocationStrategy::Reserved,
                infer_slaac_eui64_addresses: false,
            },
            txn,
            NetworkSegmentControllerState::Ready,
        )
        .await
    }

    #[crate::sqlx_test]
    async fn admin_free_counts_include_parked_and_other_segment_owners(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let static_assignments = persist_static_assignments_segment(&mut txn).await?;
        let active_address: IpAddr = "192.0.2.2".parse()?;
        let parked_address: IpAddr = "192.0.2.3".parse()?;
        crate::machine_interface::preallocate_machine_interface(
            txn.as_mut(),
            "aa:bb:cc:dd:49:21".parse()?,
            active_address,
            None,
        )
        .await?;
        txn.commit().await?;

        // A separate reader can see the fallback segment, but not this parked address or prefix.
        let mut txn = pool.txn_begin().await?;
        crate::machine_interface_address::insert_reserved(
            txn.as_mut(),
            "aa:bb:cc:dd:49:22".parse()?,
            parked_address,
            model::allocation_type::AllocationType::Static,
        )
        .await?;

        // Add the managed prefix after the static assignment so its owner
        // remains on `static-assignments` while using an address in this prefix.
        let segment = persist(
            crate::test_support::network_segment::admin_segment(
                "globally-owned-free-counts",
                "192.0.2.0/29",
                "192.0.2.1",
                2,
            ),
            &mut txn,
            NetworkSegmentControllerState::Ready,
        )
        .await?;
        let matched = for_static_address(&mut txn, active_address).await?;
        assert_eq!(matched.id, segment.id);

        let filter = ObjectColumnFilter::One(IdColumn, &segment.id);
        let options = NetworkSegmentSearchConfig {
            include_num_free_ips: true,
            ..Default::default()
        };
        let pending = find_by(&mut txn, filter.clone(), options).await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].prefixes.len(), 1);
        // Five eligible hosts (.2 through .6), minus the active and parked owners.
        assert_eq!(pending[0].prefixes[0].num_free_ips, Some(3));
        txn.commit().await?;

        let mut conn = pool.acquire().await?;
        let owner =
            crate::machine_interface_address::find_by_address(conn.as_mut(), active_address)
                .await?
                .expect("the static assignment should remain active");
        assert_eq!(owner.segment_id, static_assignments.id);
        let parked = crate::machine_interface_address::find_reserved(
            conn.as_mut(),
            None,
            Some(parked_address),
        )
        .await?;
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].address, parked_address);

        let found = find_by(conn.as_mut(), filter, options).await?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].prefixes.len(), 1);
        assert_eq!(found[0].prefixes[0].num_free_ips, Some(3));

        Ok(())
    }

    #[crate::sqlx_test]
    async fn for_prefix_containing_address_ignores_dhcpv6_link_address(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let link_address = "2001:db8:ffff::1";

        // A DHCPv6 link-address outside the prefix must not make the segment
        // own that address for static assignment.
        persist_test_segment(
            &pool,
            "link-only",
            "2001:db8:a::/64",
            None,
            Some(link_address),
        )
        .await?;
        let mut txn = pool.txn_begin().await?;
        let segment = for_prefix_containing_address(&mut txn, link_address.parse()?).await?;
        assert!(segment.is_none());
        txn.rollback().await?;

        // If another segment's real prefix contains the same address, static
        // ownership follows the prefix, not the link-address equality branch.
        let owner_segment =
            persist_test_segment(&pool, "prefix-owner", "2001:db8:ffff::/64", None, None).await?;
        let mut txn = pool.txn_begin().await?;
        let segment = for_prefix_containing_address(&mut txn, link_address.parse()?)
            .await?
            .expect("prefix-containing segment should resolve");
        assert_eq!(segment.id, owner_segment);
        txn.rollback().await?;

        Ok(())
    }

    #[crate::sqlx_test]
    async fn for_relay_prefers_exact_dhcpv6_link_address_over_prefix_containment(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let relay = "2001:db8:ffff::1";

        // One segment matches only because its managed prefix contains the relay.
        persist_test_segment(&pool, "prefix-owner", "2001:db8:ffff::/64", None, None).await?;

        // The other segment owns the relay by exact DHCPv6 link-address.
        let exact_segment =
            persist_test_segment(&pool, "link-owner", "2001:db8:a::/64", None, Some(relay)).await?;

        // The exact link-address match should disambiguate the relay lookup.
        let mut txn = pool.txn_begin().await?;
        let segment = for_relay(&mut txn, relay.parse()?)
            .await?
            .expect("relay should resolve to exact link-address segment");
        assert_eq!(segment.id, exact_segment);
        txn.rollback().await?;

        Ok(())
    }

    // A brand-new network is declared but no segment exists yet and no
    // snapshot has been recorded. reconcile_network_defs must return it in
    // the to-create list and leave all writes to the caller.
    #[crate::sqlx_test]
    async fn test_reconcile_network_defs_brand_new_is_returned(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let def = NetworkDefinition {
            segment_type: NetworkDefinitionSegmentType::Admin,
            prefix: "192.168.1.0/24".parse().unwrap(),
            prefix_v6: None,
            gateway: Some("192.168.1.1".parse().unwrap()),
            dhcpv6_link_address: None,
            mtu: 1500,
            reserve_first: 5,
            allocation_strategy: Default::default(),
            infer_slaac_eui64_addresses: false,
            vpc_name: None,
        };

        let mut txn = pool.txn_begin().await?;
        let declared: HashMap<String, NetworkDefinition> = [("brand-new".to_string(), def.clone())]
            .into_iter()
            .collect();

        let to_create = reconcile_network_defs(
            &mut txn,
            &declared,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;

        // reconcile must not have written a snapshot for a brand-new network.
        let stored = stored_def(txn.as_mut(), "brand-new").await?;
        assert!(
            stored.is_none(),
            "reconcile must not write a snapshot for a brand-new network; \
             that is the caller's responsibility"
        );

        // reconcile must not have created a network_segments row.
        assert!(
            !segment_exists(&mut txn, "brand-new").await?,
            "reconcile must not create a network_segments row for a brand-new network"
        );

        // reconcile must return the brand-new network so the caller can create it.
        assert_eq!(
            to_create,
            vec![("brand-new".to_string(), def)],
            "brand-new network must appear in the returned to-create list"
        );

        txn.rollback().await?;
        Ok(())
    }

    // Test-only constructor for a `NetworkDefinition` with sensible defaults
    fn def(prefix: &str, gateway: &str) -> NetworkDefinition {
        NetworkDefinition {
            segment_type: NetworkDefinitionSegmentType::Admin,
            prefix: prefix.parse().unwrap(),
            prefix_v6: None,
            gateway: Some(gateway.parse().unwrap()),
            dhcpv6_link_address: None,
            mtu: 1500,
            reserve_first: 3,
            allocation_strategy: Default::default(),
            infer_slaac_eui64_addresses: false,
            vpc_name: None,
        }
    }

    fn declared_one(name: &str, def: NetworkDefinition) -> HashMap<String, NetworkDefinition> {
        [(name.to_string(), def)].into_iter().collect()
    }

    // A segment row exists in `network_segments` but has no `network_def`
    // snapshot
    // Reconcile must record the snapshot without re-creating the segment.
    #[crate::sqlx_test]
    async fn reconcile_network_defs_backfills_existing_segment(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        minimum_segment_data(&pool, "pre-existing").await?;

        let mut txn = pool.txn_begin().await?;
        let def = def("192.168.1.0/24", "192.168.1.1");

        let to_create = reconcile_network_defs(
            &mut txn,
            &declared_one("pre-existing", def.clone()),
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        assert!(
            to_create.is_empty(),
            "this arm must not add networks to the to-create list"
        );

        let stored = stored_def(txn.as_mut(), "pre-existing").await?;
        assert_eq!(stored.as_ref(), Some(&def), "snapshot must be backfilled");
        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn reconcile_network_defs_defers_draining_candidates(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let deleted = minimum_segment_data(&pool, "draining").await?;
        sqlx::query("UPDATE network_segments SET deleted=NOW() WHERE id=$1")
            .bind(deleted)
            .execute(&pool)
            .await?;
        assert!(segment_id_exists(&pool, deleted).await?);
        assert!(!segment_id_exists(&pool, NetworkSegmentId::new()).await?);
        let def = def("192.168.1.0/24", "192.168.1.1");
        let instrumentation = carbide_instrument::Instrumentation::noop();
        let mut txn = pool.txn_begin().await?;
        assert!(!reconcile_network_def(&mut txn, "draining", &def, &instrumentation).await?);
        assert!(stored_def(&mut *txn, "draining").await?.is_none());
        txn.rollback().await?;

        // A live sibling must not receive the draining row's declaration, even
        // before a saved snapshot establishes that previous identity.
        let live = minimum_segment_data(&pool, "draining").await?;
        let mut txn = pool.txn_begin().await?;
        assert!(!reconcile_network_def(&mut txn, "draining", &def, &instrumentation).await?);
        assert!(stored_def(&mut *txn, "draining").await?.is_none());
        insert_network_def(&mut txn, "draining", deleted, &def).await?;
        txn.commit().await?;

        // The controller can hold a physical DELETE uncommitted while startup
        // reconciles the live sibling. Neither candidate selection nor saved
        // identity inspection may lock the draining row.
        let mut deletion = pool.txn_begin().await?;
        sqlx::query("DELETE FROM network_segments WHERE id=$1")
            .bind(deleted)
            .execute(&mut *deletion)
            .await?;
        let mut txn = pool.txn_begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '100ms'")
            .execute(&mut *txn)
            .await?;
        let candidates = find_reconciliation_candidates(&mut txn, "draining").await?;
        assert_eq!(candidates.live, vec![live]);
        assert!(candidates.draining);
        assert!(
            !reconcile_network_def_with_candidates(
                &mut txn,
                "draining",
                &def,
                &candidates,
                &instrumentation,
            )
            .await?
        );
        let stored = stored_def_with_segment_id(&mut *txn, "draining").await?;
        assert_eq!(stored, Some((deleted, def.clone())));
        txn.commit().await?;
        deletion.commit().await?;

        // Physical deletion cascades the previous snapshot. A later seed pass
        // can now adopt the one remaining live identity.
        let mut txn = pool.txn_begin().await?;
        assert!(!reconcile_network_def(&mut txn, "draining", &def, &instrumentation).await?);
        let stored = stored_def_with_segment_id(&mut *txn, "draining").await?;
        assert_eq!(stored, Some((live, def)));
        txn.commit().await?;
        Ok(())
    }

    // Segment + snapshot both already exist and match the declaration
    #[crate::sqlx_test]
    async fn reconcile_network_defs_in_sync_is_noop(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment_id = minimum_segment_data(&pool, "stable").await?;

        let mut txn = pool.txn_begin().await?;
        let def = def("192.168.1.0/24", "192.168.1.1");
        insert_network_def(&mut txn, "stable", segment_id, &def).await?;

        txn.commit().await?;
        let mut txn = pool.txn_begin().await?;
        let to_create = reconcile_network_defs(
            &mut txn,
            &declared_one("stable", def.clone()),
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        assert!(
            to_create.is_empty(),
            "this arm must not add networks to the to-create list"
        );

        let blocked =
            sqlx::query("SELECT id FROM network_segments WHERE id = $1 FOR UPDATE NOWAIT")
                .bind(segment_id)
                .execute(&pool)
                .await
                .expect_err("reconciliation keeps the parent alive");
        assert_eq!(
            blocked
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("55P03")
        );
        // The controller can still update this segment while startup keeps its
        // batch transaction open. Setup committed before reconciliation took the lock.
        sqlx::query("SELECT id FROM network_segments WHERE id = $1 FOR NO KEY UPDATE NOWAIT")
            .bind(segment_id)
            .execute(&pool)
            .await?;

        let stored = stored_def(txn.as_mut(), "stable").await?;
        assert_eq!(
            stored.as_ref(),
            Some(&def),
            "in-sync snapshot must be left untouched",
        );
        txn.rollback().await?;
        Ok(())
    }

    // Segment + snapshot exist, but the declared definition has drifted
    // since seed. Reconcile must warn and leave the stored snapshot alone,
    // not silently reapply the new declaration.
    #[crate::sqlx_test]
    async fn reconcile_network_defs_drift_does_not_apply(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment_id = minimum_segment_data(&pool, "drifty").await?;

        let mut txn = pool.txn_begin().await?;
        let original = def("192.168.1.0/24", "192.168.168.1");
        let drifted = def("10.0.0.0/24", "10.0.0.1");
        insert_network_def(&mut txn, "drifty", segment_id, &original).await?;

        let to_create = reconcile_network_defs(
            &mut txn,
            &declared_one("drifty", drifted.clone()),
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        assert!(
            to_create.is_empty(),
            "this arm must not add networks to the to-create list"
        );

        let stored = stored_def(txn.as_mut(), "drifty").await?;
        assert_eq!(
            stored.as_ref(),
            Some(&original),
            "drift path must not overwrite the stored snapshot",
        );
        txn.rollback().await?;
        Ok(())
    }

    // A snapshot exists for a network that is no longer mentioned in any
    // declared config — typical of an operator removing the definition.
    // Reconcile must warn but not delete the snapshot
    #[crate::sqlx_test]
    async fn reconcile_network_defs_dropped_declaration_is_orphaned(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment_id = minimum_segment_data(&pool, "abandoned").await?;

        let mut txn = pool.txn_begin().await?;
        let def = def("192.168.1.0/24", "192.168.1.1");
        insert_network_def(&mut txn, "abandoned", segment_id, &def).await?;

        let empty: HashMap<String, NetworkDefinition> = HashMap::new();
        let to_create = reconcile_network_defs(
            &mut txn,
            &empty,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        assert!(
            to_create.is_empty(),
            "this arm must not add networks to the to-create list"
        );

        let stored = stored_def(txn.as_mut(), "abandoned").await?;
        assert_eq!(
            stored.as_ref(),
            Some(&def),
            "dropped declarations must not be deleted from network_def",
        );
        assert!(
            segment_exists(&mut txn, "abandoned").await?,
            "dropped declarations must not be deleted from network_segments",
        );
        txn.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn final_delete_waits_for_duid_lease_expiration(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment = minimum_segment_data(&pool, "duid-drain").await?;
        let mut txn = pool.txn_begin().await?;
        sqlx::query(
            "INSERT INTO machine_interface_addresses
            (address, duid_segment_id, duid, iaid, duid_expires_at)
            VALUES ('2001:db8::1', $1, decode('000400000000000000000000000000000001','hex'),
                    1, now() + interval '1 hour')",
        )
        .bind(segment)
        .execute(&mut *txn)
        .await?;
        assert!(matches!(
            final_delete(segment, &mut txn).await,
            Err(DatabaseError::NetworkSegmentDelete(_))
        ));
        sqlx::query("UPDATE machine_interface_addresses SET duid_expires_at = now() WHERE duid_segment_id = $1")
            .bind(segment).execute(&mut *txn).await?;
        assert_eq!(final_delete(segment, &mut txn).await?, segment);
        txn.commit().await?;
        Ok(())
    }

    // Deleting a segment via `final_delete` must cascade-delete its
    // `network_def` snapshot.
    #[crate::sqlx_test]
    async fn final_delete_cascades_to_network_def(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment_id = minimum_segment_data(&pool, "doomed").await?;

        // Seed the snapshot in its own committed transaction so it
        // survives into the next one where we run `final_delete`.
        let mut txn = pool.txn_begin().await?;
        let def = def("192.168.1.0/24", "192.168.1.1");
        insert_network_def(&mut txn, "doomed", segment_id, &def).await?;
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        final_delete(segment_id, &mut txn).await?;
        txn.commit().await?;

        let mut txn = pool.txn_begin().await?;
        assert!(
            stored_def(txn.as_mut(), "doomed").await?.is_none(),
            "deleting a segment must cascade-delete its network_def snapshot",
        );
        assert!(
            !segment_exists(&mut txn, "doomed").await?,
            "segment row should be gone after final_delete",
        );
        Ok(())
    }

    /// `final_delete` must recheck the allocation predicate in its own
    /// transaction so a network configuration that retains only a prefix
    /// cannot disappear between the controller drain check and physical
    /// deletion.
    #[crate::sqlx_test]
    async fn final_delete_rejects_instance_network_config_reference(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let segment_id = minimum_segment_data(&pool, "still-referenced").await?;
        let machine_id = uuid::Uuid::new_v4();
        let mut txn = pool.txn_begin().await?;
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(txn.as_mut())
            .await?;
        sqlx::query(
            "INSERT INTO instances (machine_id, network_config) \
             VALUES ($1, jsonb_build_object( \
                 'interfaces', jsonb_build_array( \
                     jsonb_build_object('network_segment_id', $2::text))))",
        )
        .bind(machine_id)
        .bind(segment_id)
        .execute(txn.as_mut())
        .await?;

        let error = final_delete(segment_id, &mut txn)
            .await
            .expect_err("referenced segment must remain present");
        assert!(matches!(
            error,
            DatabaseError::NetworkSegmentDelete(message)
                if message.contains("allocations still reference it")
        ));
        assert!(
            segment_exists(txn.as_mut(), "still-referenced").await?,
            "failed final deletion must retain the segment",
        );
        txn.rollback().await?;
        Ok(())
    }

    /// A held physical IP must time out on the server, even when the site
    /// disables lock_timeout. A shorter operator limit still takes precedence.
    #[crate::sqlx_test]
    async fn static_assignment_address_wait_respects_the_shorter_lock_timeout(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let address = "192.0.2.2".parse()?;
        let mut holder = pool.txn_begin().await?;
        lock_static_assignment_address(&mut holder, address).await?;

        // Keep the holder live across both attempts. The outer timer only
        // catches a broken cap; the expected error must come from PostgreSQL.
        for (operator_ms, cap_ms) in [("0", 25), ("25", 30_000)] {
            let mut waiter = pool.txn_begin().await?;
            sqlx::query("SELECT set_config('lock_timeout', $1, true)")
                .bind(operator_ms)
                .execute(waiter.as_mut())
                .await?;
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                wait_for_physical_address(&mut waiter, address, cap_ms),
            )
            .await?
            .expect_err("the holder still owns the IP");
            assert!(
                matches!(&error, DatabaseError::FailedPrecondition(message) if message.contains(&address.to_string())),
                "operator limit {operator_ms}, app limit {cap_ms}: {error}"
            );
            waiter.rollback().await?;
        }
        holder.rollback().await?;

        // The competing owner can finish before the blocking query starts.
        // A successful wait must leave later statements at the site's limit.
        let mut waiter = pool.txn_begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(waiter.as_mut())
            .await?;
        wait_for_physical_address(&mut waiter, address, 25).await?;
        let restored: String =
            sqlx::query_scalar("SELECT setting FROM pg_settings WHERE name = 'lock_timeout'")
                .fetch_one(waiter.as_mut())
                .await?;
        assert_eq!(restored, "5000");
        waiter.rollback().await?;
        Ok(())
    }

    /// An unmarked static address stays with its interface when a physical
    /// segment is introduced over it. The pool can also skip another
    /// assignment in progress, while a Tenant SVI is independent of either.
    #[crate::sqlx_test]
    async fn svi_selection_respects_committed_and_pending_static_assignments(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let anchor = persist_static_assignments_segment(&mut setup).await?;
        let vpc_id = crate::test_support::vpc::insert_vpc(setup.as_mut(), "svi-over-static").await;
        let address: IpAddr = "192.0.2.2".parse()?;
        let interface = crate::machine_interface::create(
            setup.as_mut(),
            &[anchor],
            &"02:00:00:00:98:92".parse()?,
            true,
            AddressSelectionStrategy::StaticAddress(address),
            None,
        )
        .await?;
        setup.commit().await?;

        // Hold consecutive manual assignment keys without publishing any rows.
        // A pool with space past that busy run must still select a free IP.
        let mut pending = pool.txn_begin().await?;
        for octet in 3..=10 {
            lock_static_assignment_address(&mut pending, IpAddr::from([192, 0, 2, octet])).await?;
        }
        let next = "192.0.2.11".parse()?;
        for (segment_type, reserved, expected_svi) in [
            (NetworkSegmentType::Admin, 3, None),
            (NetworkSegmentType::Admin, 2, Some(next)),
            (NetworkSegmentType::HostInband, 2, Some(next)),
            (NetworkSegmentType::Tenant, 3, Some(address)),
        ] {
            // A Tenant gateway may use exactly the IP a physical writer is claiming.
            if segment_type == NetworkSegmentType::Tenant {
                lock_static_assignment_address(&mut pending, address).await?;
            }
            // Roll back each prefix so the next case sees the same committed interface.
            let mut txn = pool.txn_begin().await?;
            let definition = NewNetworkSegment {
                segment_type,
                vpc_id: Some(vpc_id),
                ..crate::test_support::network_segment::admin_segment(
                    "svi-over-static",
                    "192.0.2.0/28",
                    "192.0.2.1",
                    reserved,
                )
            };
            let segment =
                persist(definition, &mut txn, NetworkSegmentControllerState::Ready).await?;
            let allocation = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                allocate_svi_ip(&segment, &mut txn),
            )
            .await?;
            match expected_svi {
                Some(expected) => assert_eq!(allocation?, expected, "{segment_type}"),
                None => assert!(
                    matches!(
                        allocation, Err(DatabaseError::FailedPrecondition(message))
                            if message.contains(&address.to_string())
                    ),
                    "a designated physical SVI cannot move to another address"
                ),
            }
            let prefix = crate::network_prefix::find(txn.as_mut(), segment.prefixes[0].id).await?;
            assert_eq!(prefix.svi_ip, expected_svi, "{segment_type}");
            let owner = crate::machine_interface::find_one(txn.as_mut(), interface.id).await?;
            assert_eq!(owner.addresses, [address], "{segment_type}");
            assert_eq!(owner.segment_id, interface.segment_id, "{segment_type}");
            txn.rollback().await?;
        }
        pending.rollback().await?;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn physical_svi_can_claim_the_last_address_after_duid_expiry(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let link = "2001:db8:1::1";
        persist_test_segment(&pool, "duid-svi", "2001:db8::/127", None, Some(link)).await?;
        let mut txn = pool.txn_begin().await?;
        let relay = link.parse()?;
        let segment = for_relay(&mut txn, relay).await?.expect("configured relay");
        let prefix = lock_duid_allocation_prefix(&mut txn, &segment, relay)
            .await?
            .expect("relay belongs to the segment");
        let address = crate::machine_interface::acquire_duid_address(
            &mut txn,
            &segment,
            &prefix,
            relay,
            b"\x00\x02\x00\x00\x00\x09client",
            1,
            600,
        )
        .await?;
        assert!(matches!(
            allocate_svi_ip(&segment, &mut txn).await,
            Err(DatabaseError::DhcpError(
                crate::ip_allocator::DhcpError::PrefixExhausted(_)
            ))
        ));
        sqlx::query(
            "UPDATE machine_interface_addresses SET duid_expires_at = now() WHERE address = $1",
        )
        .bind(address)
        .execute(txn.as_mut())
        .await?;
        assert_eq!(allocate_svi_ip(&segment, &mut txn).await?, address);
        assert_eq!(
            crate::network_prefix::find(txn.as_mut(), prefix.id)
                .await?
                .svi_ip,
            Some(address)
        );
        txn.rollback().await?;
        Ok(())
    }

    /// The last pool candidate can be temporarily busy or permanently owned.
    /// A retry is useful only in the former case.
    #[crate::sqlx_test]
    async fn physical_svi_distinguishes_a_busy_pool_from_an_exhausted_one(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup = pool.txn_begin().await?;
        let segment = persist(
            crate::test_support::network_segment::admin_segment(
                "tight-svi",
                "192.0.2.0/30",
                "192.0.2.1",
                2,
            ),
            &mut setup,
            NetworkSegmentControllerState::Ready,
        )
        .await?;
        setup.commit().await?;

        let only_address = "192.0.2.2".parse()?;
        let mut manual = pool.txn_begin().await?;
        lock_static_assignment_address(&mut manual, only_address).await?;
        let deadline = std::time::Duration::from_secs(10);
        let mut allocation = pool.txn_begin().await?;
        let error = tokio::time::timeout(deadline, allocate_svi_ip(&segment, &mut allocation))
            .await?
            .expect_err("the only candidate is being assigned");
        assert!(
            matches!(error, DatabaseError::SviAddressBusy(ip) if ip == only_address),
            "{error}"
        );
        allocation.rollback().await?;

        // Commit the pending assignment, then retry from a fresh transaction.
        let owner = crate::machine_interface::create(
            manual.as_mut(),
            std::slice::from_ref(&segment),
            &"02:00:00:00:98:92".parse()?,
            true,
            AddressSelectionStrategy::StaticAddress(only_address),
            None,
        )
        .await?;
        manual.commit().await?;
        let mut retry = pool.txn_begin().await?;
        let exhausted = allocate_svi_ip(&segment, &mut retry)
            .await
            .expect_err("the pool has no remaining address");
        assert!(
            matches!(
                exhausted,
                DatabaseError::DhcpError(crate::ip_allocator::DhcpError::PrefixExhausted(_))
            ),
            "{exhausted}"
        );
        retry.rollback().await?;
        assert_eq!(
            crate::network_prefix::find(&pool, segment.prefixes[0].id)
                .await?
                .svi_ip,
            None
        );
        assert_eq!(
            crate::machine_interface::find_one(&pool, owner.id)
                .await?
                .addresses,
            [only_address]
        );
        Ok(())
    }

    /// The third address is a designated SVI, not a choice from the free pool. If a
    /// physical MAC already owns it, keep the reservation until the operator releases it.
    #[crate::sqlx_test]
    async fn designated_physical_svi_waits_for_release_of_parked_address(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // HostInband is classified as tenant for allocator routing, but not ownership.
        for segment_type in [NetworkSegmentType::Admin, NetworkSegmentType::HostInband] {
            let mut txn = pool.txn_begin().await?;
            let address: IpAddr = "192.0.2.2".parse()?;
            let mac = "02:00:00:00:99:71".parse()?;
            crate::machine_interface_address::insert_reserved(
                txn.as_mut(),
                mac,
                address,
                model::allocation_type::AllocationType::Static,
            )
            .await?;
            let mut definition = crate::test_support::network_segment::admin_segment(
                "designated-svi",
                "192.0.2.0/29",
                "192.0.2.1",
                3,
            );
            definition.segment_type = segment_type;
            let segment =
                persist(definition, &mut txn, NetworkSegmentControllerState::Ready).await?;
            // An exact release must leave this same MAC's other family untouched.
            let sibling = "2001:db8::2".parse()?;
            crate::machine_interface_address::insert_reserved(
                txn.as_mut(),
                mac,
                sibling,
                model::allocation_type::AllocationType::Static,
            )
            .await?;
            let reservations =
                crate::machine_interface_address::find_reserved(txn.as_mut(), Some(mac), None)
                    .await?;

            let error = allocate_svi_ip(&segment, &mut txn).await.unwrap_err();
            assert!(
                matches!(&error, DatabaseError::FailedPrecondition(message)
            if message.contains(&address.to_string())
                && message.contains("192.0.2.0/29")
                && !message.contains(&mac.to_string())),
                "{error}"
            );
            let prefix_id = segment.prefixes[0].id;
            assert_eq!(
                crate::network_prefix::find(txn.as_mut(), prefix_id)
                    .await?
                    .svi_ip,
                None
            );
            // Supplying both selectors is an intersection, never a union.
            assert!(
                crate::machine_interface_address::release_reserved(
                    txn.as_mut(),
                    Some("02:00:00:00:99:72".parse()?),
                    Some(address),
                )
                .await?
                .is_empty()
            );
            assert_eq!(
                crate::machine_interface_address::find_reserved(txn.as_mut(), Some(mac), None,)
                    .await?,
                reservations
            );
            let released = crate::machine_interface_address::release_reserved(
                txn.as_mut(),
                Some(mac),
                Some(address),
            )
            .await?;
            assert_eq!(released, [address]);
            assert_eq!(allocate_svi_ip(&segment, &mut txn).await?, address);
            assert_eq!(
                crate::network_prefix::find(txn.as_mut(), prefix_id)
                    .await?
                    .svi_ip,
                Some(address)
            );
            assert_eq!(
                crate::machine_interface_address::find_reserved(txn.as_mut(), Some(mac), None,)
                    .await?,
                reservations
                    .into_iter()
                    .filter(|row| row.address == sibling)
                    .collect::<Vec<_>>()
            );
            txn.rollback().await?;
        }
        Ok(())
    }

    /// HostInband shares physical addresses, whereas the same number is available
    /// to a tenant, whether its SVI is selected from the pool or designated.
    #[crate::sqlx_test]
    async fn svi_selection_respects_the_parked_address_namespace(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (segment_type, prefix, reserved, parked, expected) in [
            (
                NetworkSegmentType::HostInband,
                "2001:db8::/124",
                2,
                "2001:db8::2",
                "2001:db8::3",
            ),
            (
                NetworkSegmentType::Admin,
                "192.0.2.0/29",
                2,
                "192.0.2.2",
                "192.0.2.3",
            ),
            (
                NetworkSegmentType::Tenant,
                "192.0.2.0/29",
                2,
                "192.0.2.2",
                "192.0.2.2",
            ),
            (
                NetworkSegmentType::Tenant,
                "192.0.2.0/29",
                3,
                "192.0.2.2",
                "192.0.2.2",
            ),
        ] {
            let mut txn = pool.txn_begin().await?;
            crate::machine_interface_address::insert_reserved(
                txn.as_mut(),
                "02:00:00:00:99:71".parse()?,
                parked.parse()?,
                model::allocation_type::AllocationType::Static,
            )
            .await?;
            let reservations = crate::machine_interface_address::find_reserved(
                txn.as_mut(),
                None,
                Some(parked.parse()?),
            )
            .await?;
            let mut definition = crate::test_support::network_segment::admin_segment(
                "svi-namespace",
                "192.0.2.0/29",
                "192.0.2.1",
                reserved,
            );
            definition.segment_type = segment_type;
            definition.prefixes[0].prefix = prefix.parse()?;
            if definition.prefixes[0].prefix.is_ipv6() {
                definition.prefixes[0].gateway = None;
            }
            let segment =
                persist(definition, &mut txn, NetworkSegmentControllerState::Ready).await?;
            assert_eq!(
                allocate_svi_ip(&segment, &mut txn).await?,
                expected.parse::<IpAddr>()?,
                "{segment_type:?} with {reserved} reserved addresses"
            );
            assert_eq!(
                crate::network_prefix::find(txn.as_mut(), segment.prefixes[0].id)
                    .await?
                    .svi_ip,
                Some(expected.parse()?)
            );
            assert_eq!(
                crate::machine_interface_address::find_reserved(
                    txn.as_mut(),
                    None,
                    Some(parked.parse()?),
                )
                .await?,
                reservations
            );
            txn.rollback().await?;
        }
        Ok(())
    }

    /// SVI allocation must lock the `instance_addresses` table before it
    /// updates any prefix row. Otherwise, a tenant segment whose prefixes
    /// reserve different numbers of addresses can deadlock with final deletion:
    /// allocation holds the first prefix row and waits for the table lock while
    /// deletion holds the table lock and waits for that prefix row.
    #[crate::sqlx_test]
    async fn tenant_svi_allocation_locks_before_mixed_prefix_updates(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut setup_txn = pool.txn_begin().await?;
        let mut segment = persist(
            NewNetworkSegment {
                id: NetworkSegmentId::new(),
                name: "mixed-svi-lock-order".to_string(),
                subdomain_id: None,
                vpc_id: None,
                mtu: 1500,
                prefixes: vec![
                    NewNetworkPrefix {
                        prefix: "198.51.100.0/29".parse()?,
                        gateway: None,
                        dhcpv6_link_address: None,
                        num_reserved: 3,
                    },
                    NewNetworkPrefix {
                        prefix: "2001:db8:2403::/64".parse()?,
                        gateway: None,
                        dhcpv6_link_address: None,
                        num_reserved: 0,
                    },
                ],
                vlan_id: None,
                vni: None,
                segment_type: NetworkSegmentType::Tenant,
                can_stretch: Some(true),
                allocation_strategy: Default::default(),
                infer_slaac_eui64_addresses: false,
            },
            setup_txn.as_mut(),
            NetworkSegmentControllerState::Ready,
        )
        .await?;
        setup_txn.commit().await?;

        // `json_agg` does not promise prefix order. Force the dangerous order:
        // update the third address directly, then fall back to the allocator.
        segment
            .prefixes
            .sort_by_key(|prefix| std::cmp::Reverse(prefix.num_reserved));
        assert_eq!(segment.prefixes[0].num_reserved, 3);
        assert_eq!(segment.prefixes[1].num_reserved, 0);

        let mut deletion_txn = pool.txn_begin().await?;
        let deletion_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(deletion_txn.as_mut())
            .await?;
        sqlx::query("LOCK TABLE instance_addresses IN ACCESS SHARE MODE")
            .execute(deletion_txn.as_mut())
            .await?;

        let allocation_pool = pool.clone();
        let segment_id = segment.id;
        let allocation_task = tokio::spawn(async move {
            let mut txn = allocation_pool.txn_begin().await.unwrap();
            let result = allocate_svi_ip(&segment, &mut txn).await;
            if result.is_ok() {
                txn.commit().await.unwrap();
            } else {
                txn.rollback().await.unwrap();
            }
            result
        });

        // Wait until allocation reaches the table boundary held above. With
        // the correct order it has not touched either prefix row yet.
        let mut allocation_is_blocked = false;
        for _ in 0..300 {
            allocation_is_blocked = sqlx::query_scalar(
                r#"SELECT EXISTS (
                    SELECT 1
                    FROM pg_stat_activity AS activity
                    WHERE activity.datname = current_database()
                      AND activity.wait_event_type = 'Lock'
                      AND $1 = ANY(pg_blocking_pids(activity.pid))
                      AND activity.query ILIKE
                          '%LOCK TABLE instance_addresses IN ACCESS EXCLUSIVE MODE%'
                )"#,
            )
            .bind(deletion_pid)
            .fetch_one(&pool)
            .await?;
            if allocation_is_blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            allocation_is_blocked,
            "SVI allocation never reached the lock on instance_addresses",
        );

        // Acquiring the table lock before the prefix lock lets this delete
        // finish. Roll it back so the waiting allocator can resume against the
        // restored rows.
        assert_eq!(
            final_delete(segment_id, &mut deletion_txn).await?,
            segment_id,
        );
        deletion_txn.rollback().await?;

        allocation_task
            .await
            .expect("SVI allocation task must complete")
            .expect("SVI allocation must resume after deletion rollback");
        Ok(())
    }

    // `network_segments.name` is not UNIQUE at the DB layer, so two rows
    // can share a name Reconcile's backfill
    // path can't tell which one to attach a snapshot to, so it must
    // skip rather than guess.
    #[crate::sqlx_test]
    async fn reconcile_network_defs_skips_backfill_on_duplicate_names(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Two segments, same name, neither has a snapshot.
        let selected = minimum_segment_data(&pool, "ambiguous").await?;
        minimum_segment_data(&pool, "ambiguous").await?;

        let mut txn = pool.txn_begin().await?;
        let def = def("192.168.1.0/24", "192.168.1.1");

        let to_create = reconcile_network_defs(
            &mut txn,
            &declared_one("ambiguous", def.clone()),
            &carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        assert!(
            to_create.is_empty(),
            "this arm must not add networks to the to-create list"
        );

        assert!(
            stored_def(txn.as_mut(), "ambiguous").await?.is_none(),
            "backfill must skip when multiple segments share the declared name",
        );
        insert_network_def(&mut txn, "ambiguous", selected, &def).await?;
        let mut drifted = def.clone();
        drifted.mtu = 9000;
        let (result, logs) =
            carbide_instrument::testing::capture_logs_async(reconcile_network_def(
                &mut txn,
                "ambiguous",
                &drifted,
                &carbide_instrument::Instrumentation::noop(),
            ))
            .await;
        assert!(!result?);
        assert!(
            logs.iter()
                .any(|log| log.metadata_name == "config_definition_drifted"
                    && log.field("name") == Some("ambiguous"))
        );
        assert_eq!(
            stored_def_with_segment_id(&mut *txn, "ambiguous").await?,
            Some((selected, def))
        );
        txn.rollback().await?;
        Ok(())
    }
}
