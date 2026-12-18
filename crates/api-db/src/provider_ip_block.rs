// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provider address space and its Allocation grants. Mutating callers take the
//! tenant prefix overlap lock before reading membership or choosing a CIDR.
use std::collections::HashSet;

use carbide_network::ip::ipset::IpSet;
use carbide_network::ip::prefix::IpPrefix;
use carbide_uuid::network::{NetworkPrefixId, NetworkSegmentId};
use carbide_uuid::site_prefix::SitePrefixId;
use carbide_uuid::vpc::{VpcId, VpcPrefixId};
use ipnetwork::IpNetwork;
use model::provider_ip_block::{
    AllocationRequest, GrantRequest, PrefixSelection, ProviderIpBlock, ProviderIpRoutingType,
    SourceRegistration,
};
use model::site_prefix::{SitePrefixAuthority, SitePrefixLifecycleState};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// Find source or grant IDs matching every supplied inventory filter, ordered by ID.
pub async fn find_ids(
    conn: impl DbReader<'_>,
    tenant: Option<&str>,
    allocation: Option<Uuid>,
    segment: Option<NetworkSegmentId>,
    vpc_prefix: Option<VpcPrefixId>,
) -> DatabaseResult<Vec<Uuid>> {
    let sql = "SELECT b.id FROM provider_ip_blocks b
        WHERE ($1::text IS NULL OR b.tenant_organization_id = $1)
        AND ($2::uuid IS NULL OR b.allocation_id = $2)
        AND ($3::uuid IS NULL OR EXISTS (SELECT 1 FROM network_prefixes np
             WHERE np.segment_id = $3 AND np.provider_ip_block_id = b.id))
        AND ($4::uuid IS NULL OR EXISTS (SELECT 1 FROM network_vpc_prefixes vp
             WHERE vp.id = $4 AND vp.provider_ip_block_id = b.id))
        ORDER BY b.id";
    sqlx::query_scalar(sql)
        .bind(tenant)
        .bind(allocation)
        .bind(segment)
        .bind(vpc_prefix)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))
}

/// Return the requested blocks with routing inherited from their provider root, ordered by ID.
pub async fn find_by_ids(
    conn: impl DbReader<'_>,
    ids: &[Uuid],
) -> DatabaseResult<Vec<ProviderIpBlock>> {
    let sql = "SELECT b.id, b.prefix, b.initial_prefix, b.selected_by_length, root.routing_type, root.prefix AS root_prefix, root.site_prefix_id AS root_site_prefix_id,
        b.site_prefix_id, b.parent_id, b.tenant_organization_id, b.allocation_id, b.allocation_constraint_id, b.constraint_type
        FROM provider_ip_blocks b JOIN provider_ip_blocks root ON root.parent_id IS NULL AND b.prefix <<= root.prefix
        WHERE b.id = ANY($1) ORDER BY b.id";
    sqlx::query_as(sql)
        .bind(ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))
}

async fn block(conn: impl DbReader<'_>, id: Uuid) -> DatabaseResult<ProviderIpBlock> {
    find_by_ids(conn, &[id])
        .await?
        .pop()
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "provider IP block",
            id: id.to_string(),
        })
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Admission {
    New,
    Retained,
}

async fn check_site_prefix(
    conn: &mut PgConnection,
    id: Option<SitePrefixId>,
    prefix: IpNetwork,
    admission: Admission,
) -> DatabaseResult<()> {
    if let Some(id) = id {
        // Reconciliation takes the namespace lock before updating operator roots.
        crate::site_prefix::lock_operator_managed_site_prefix_attachments(conn).await?;
        let root = crate::site_prefix::find_by_id_for_vpc_prefix_attachment(conn, id)
            .await?
            .ok_or_else(|| DatabaseError::NotFoundError {
                kind: "site prefix",
                id: id.to_string(),
            })?;
        if root.status.authority != SitePrefixAuthority::OperatorManaged
            || !(root.status.lifecycle_state == SitePrefixLifecycleState::Ready
                || (admission == Admission::Retained
                    && root.status.lifecycle_state == SitePrefixLifecycleState::Deleting))
            || root.config.prefix != prefix
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "SitePrefix {id} is not an eligible operator root with prefix {prefix}"
            )));
        }
    }
    Ok(())
}

fn write_error(sql: &str, id: Uuid, prefix: IpNetwork, error: sqlx::Error) -> DatabaseError {
    let reason = match error.as_database_error().and_then(|e| e.constraint()) {
        Some("provider_ip_blocks_root_overlap" | "provider_ip_blocks_sibling_overlap") => {
            format!("provider prefix {prefix} overlaps an existing block")
        }
        Some("provider_ip_blocks_allocation_constraint_id_key") => format!(
            "allocation constraint for provider IP block {id} already belongs to another grant"
        ),
        Some("provider_ip_blocks_site_prefix_id_key") => {
            "operator SitePrefix already belongs to another provider source".into()
        }
        Some("provider_ip_blocks_pkey" | "provider_ip_blocks_id_prefix_key") => {
            format!("provider IP block {id} already exists")
        }
        Some("provider_ip_blocks_allocation_id_parent_id_key") => {
            "allocation already has a grant from this source".into()
        }
        _ => return DatabaseError::query(sql, error),
    };
    DatabaseError::FailedPrecondition(reason)
}

/// Register a manual source or link it to an operator SitePrefix. A draining
/// root requires a grant already holding the source, or an atomic import.
pub async fn register_source(
    conn: &mut PgConnection,
    source: &SourceRegistration,
) -> DatabaseResult<ProviderIpBlock> {
    // A source with grants already satisfies the controller's retention check
    // as soon as its link commits. An empty source needs an atomic first import.
    let admission = if source.site_prefix_id.is_some() {
        let sql = "SELECT EXISTS (SELECT 1 FROM provider_ip_blocks WHERE parent_id = $1)";
        let has_grants: bool = sqlx::query_scalar(sql)
            .bind(source.id)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| DatabaseError::query(sql, e))?;
        if has_grants {
            Admission::Retained
        } else {
            Admission::New
        }
    } else {
        Admission::New
    };
    persist_source(conn, source, admission).await
}

async fn persist_source(
    conn: &mut PgConnection,
    source: &SourceRegistration,
    admission: Admission,
) -> DatabaseResult<ProviderIpBlock> {
    let SourceRegistration {
        id,
        prefix,
        routing_type: routing,
        site_prefix_id: site_prefix,
    } = *source;
    if site_prefix.is_some() {
        // REST derives operator routing from containment of the whole CIDR in
        // RFC 1918 or RFC 4193 space when rebuilding its SitePrefix inventory.
        let private = match prefix {
            IpNetwork::V4(net) => net.network().is_private() && net.broadcast().is_private(),
            IpNetwork::V6(net) => net.prefix() >= 7 && net.network().is_unique_local(),
        };
        let expected = if private {
            ProviderIpRoutingType::DatacenterOnly
        } else {
            ProviderIpRoutingType::Public
        };
        if routing != expected {
            return Err(DatabaseError::InvalidArgument(format!(
                "routing type does not match operator prefix {prefix}"
            )));
        }
    }
    check_site_prefix(conn, site_prefix, prefix, admission).await?;
    if let Some(existing) = find_by_ids(&mut *conn, &[id]).await?.pop() {
        if existing.parent_id.is_some()
            || existing.prefix != prefix
            || existing.routing_type != routing
            || (site_prefix.is_some()
                && existing.site_prefix_id.is_some()
                && site_prefix != existing.site_prefix_id)
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "provider IP block {id} conflicts with the registered source"
            )));
        }
        if site_prefix.is_none() || existing.site_prefix_id == site_prefix {
            return Ok(existing);
        }
        let sql = "UPDATE provider_ip_blocks SET site_prefix_id = $2 WHERE id = $1";
        sqlx::query(sql)
            .bind(id)
            .bind(site_prefix)
            .execute(&mut *conn)
            .await
            .map_err(|e| write_error(sql, id, prefix, e))?;
    } else {
        let sql = "INSERT INTO provider_ip_blocks (id, prefix, routing_type, site_prefix_id) VALUES ($1,$2,$3,$4)";
        sqlx::query(sql)
            .bind(id)
            .bind(prefix)
            .bind(routing)
            .bind(site_prefix)
            .execute(&mut *conn)
            .await
            .map_err(|e| write_error(sql, id, prefix, e))?;
    }
    block(&mut *conn, id).await
}

/// Remove a manual source once all of its grants have been released. A missing ID succeeds.
pub async fn delete_source(conn: &mut PgConnection, id: Uuid) -> DatabaseResult<()> {
    let Some(source) = find_by_ids(&mut *conn, &[id]).await?.pop() else {
        return Ok(());
    };
    if source.parent_id.is_some() || source.site_prefix_id.is_some() {
        return Err(DatabaseError::FailedPrecondition(
            "only manual provider sources can be deleted".into(),
        ));
    }
    let sql = "DELETE FROM provider_ip_blocks WHERE id = $1 AND NOT EXISTS
        (SELECT 1 FROM provider_ip_blocks WHERE parent_id = $1)";
    if sqlx::query(sql)
        .bind(id)
        .execute(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?
        .rows_affected()
        == 0
    {
        return Err(DatabaseError::FailedPrecondition(
            "provider source has tenant grants".into(),
        ));
    }
    Ok(())
}

// All retained rows occupy space, including soft-deleted resources. The VPC
// prefix covers its attached segments. Imports may overlap independent legacy
// resources, but cannot transfer an existing grant's bound children.
async fn occupied_prefixes(
    conn: impl DbReader<'_>,
    prefix: IpNetwork,
    admission: Admission,
    adopted: &[NetworkPrefixId],
) -> DatabaseResult<Vec<IpNetwork>> {
    let sql = "SELECT vp.prefix FROM network_vpc_prefixes vp WHERE vp.prefix && $1
            AND ($2 OR vp.provider_ip_block_id IS NOT NULL)
        UNION ALL
        SELECT np.prefix FROM network_prefixes np WHERE np.prefix && $1
            AND (np.vpc_prefix_id IS NULL OR np.provider_ip_block_id IS NOT NULL)
            AND ($2 OR np.provider_ip_block_id IS NOT NULL) AND NOT (np.id = ANY($3))";
    sqlx::query_scalar(sql)
        .bind(prefix)
        .bind(admission == Admission::New)
        .bind(adopted)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))
}

fn contains(parent: IpNetwork, child: IpNetwork) -> bool {
    parent.prefix() <= child.prefix() && parent.contains(child.network())
}

fn select(
    parent: IpNetwork,
    selection: PrefixSelection,
    used: Vec<IpNetwork>,
) -> DatabaseResult<IpNetwork> {
    let length = match selection {
        PrefixSelection::Exact(p) if !contains(parent, p) => {
            return Err(DatabaseError::InvalidArgument(format!(
                "requested prefix {p} must be contained within {parent}"
            )));
        }
        PrefixSelection::Exact(p) => p.prefix(),
        PrefixSelection::Length(n) => n,
    };
    if length < parent.prefix() || length > if parent.is_ipv4() { 32 } else { 128 } {
        return Err(DatabaseError::InvalidArgument(format!(
            "prefix length {length} is outside {parent}"
        )));
    }
    let exact = match selection {
        PrefixSelection::Exact(p) => Some(p),
        PrefixSelection::Length(n) if n == parent.prefix() => Some(parent),
        _ => None,
    };
    let found = if let Some(candidate) = exact {
        (!used
            .iter()
            .any(|p| contains(*p, candidate) || contains(candidate, *p)))
        .then_some(candidate)
    } else {
        crate::ip_allocator::next_available_prefix(parent, length, used)?
    };
    found.ok_or_else(|| {
        DatabaseError::ResourceExhausted(format!("available /{length} prefix in {parent}"))
    })
}

async fn child_prefixes(
    conn: impl DbReader<'_>,
    parent: Uuid,
    except: Option<Uuid>,
) -> DatabaseResult<Vec<IpNetwork>> {
    let sql = "SELECT prefix FROM provider_ip_blocks WHERE parent_id = $1 AND id IS DISTINCT FROM $2 ORDER BY prefix";
    sqlx::query_scalar(sql)
        .bind(parent)
        .bind(except)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))
}

/// Record which grant funded a direct Subnet prefix in the transaction that creates or imports it.
pub async fn bind_segment_prefix(
    conn: &mut PgConnection,
    prefix: NetworkPrefixId,
    grant: Uuid,
) -> DatabaseResult<()> {
    let sql = "UPDATE network_prefixes SET provider_ip_block_id = $2 WHERE id = $1";
    let updated = sqlx::query(sql)
        .bind(prefix)
        .bind(grant)
        .execute(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?;
    if updated.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "network_prefix",
            id: prefix.to_string(),
        });
    }
    Ok(())
}

/// Record which grant funded a VPC prefix in the transaction that creates or imports it.
pub async fn bind_vpc_prefix(
    conn: &mut PgConnection,
    prefix: VpcPrefixId,
    grant: Uuid,
) -> DatabaseResult<()> {
    let sql = "UPDATE network_vpc_prefixes SET provider_ip_block_id = $2 WHERE id = $1";
    let updated = sqlx::query(sql)
        .bind(prefix)
        .bind(grant)
        .execute(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?;
    if updated.rows_affected() == 0 {
        return Err(DatabaseError::NotFoundError {
            kind: "vpc_prefix",
            id: prefix.to_string(),
        });
    }
    Ok(())
}

async fn create_grant(
    conn: &mut PgConnection,
    allocation: Uuid,
    tenant: &str,
    request: &GrantRequest,
    admission: Admission,
) -> DatabaseResult<()> {
    let source = block(&mut *conn, request.source_id).await?;
    if source.allocation_id == Some(allocation) {
        return Err(DatabaseError::InvalidArgument(
            "an Allocation cannot grant from itself".into(),
        ));
    }
    check_site_prefix(
        conn,
        source.root_site_prefix_id,
        source.root_prefix,
        admission,
    )
    .await?;
    let mut used = child_prefixes(&mut *conn, source.id, None).await?;
    used.extend(occupied_prefixes(&mut *conn, source.prefix, admission, &[]).await?);
    let prefix = select(source.prefix, request.selection, used)?;
    let sql = "INSERT INTO provider_ip_blocks (id, parent_id, parent_prefix, prefix, allocation_id, allocation_constraint_id, tenant_organization_id, constraint_type, initial_prefix, selected_by_length)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$4,$9)";
    sqlx::query(sql)
        .bind(request.id)
        .bind(source.id)
        .bind(source.prefix)
        .bind(prefix)
        .bind(allocation)
        .bind(request.constraint_id)
        .bind(tenant)
        .bind(request.constraint_type)
        .bind(
            (admission == Admission::New)
                .then_some(matches!(request.selection, PrefixSelection::Length(_))),
        )
        .execute(&mut *conn)
        .await
        .map_err(|e| write_error(sql, request.id, prefix, e))?;
    Ok(())
}

// The REST relationship identifies the child. CIDR containment alone cannot
// distinguish independent tenant-managed resources at the same address.
async fn adopt_consumers(conn: &mut PgConnection, grant: &GrantRequest) -> DatabaseResult<()> {
    if !grant.existing_subnet_ids.is_empty() {
        let sql = "UPDATE network_prefixes np SET provider_ip_block_id = g.id
            FROM provider_ip_blocks g, network_segments ns JOIN vpcs v ON v.id = ns.vpc_id
            WHERE g.id = $1 AND np.segment_id = ns.id AND ns.id = ANY($2)
              AND ns.network_segment_type = 'tenant' AND ns.can_stretch IS DISTINCT FROM false
              AND family(np.prefix) = 4 AND np.prefix <<= g.prefix AND v.organization_id = g.tenant_organization_id
              AND (np.provider_ip_block_id IS NULL OR np.provider_ip_block_id = g.id)
              AND NOT EXISTS (SELECT 1 FROM provider_ip_blocks child WHERE child.parent_id = g.id AND child.prefix && np.prefix) RETURNING np.segment_id";
        let updated: HashSet<NetworkSegmentId> = sqlx::query_scalar(sql)
            .bind(grant.id)
            .bind(&grant.existing_subnet_ids)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| DatabaseError::query(sql, e))?
            .into_iter()
            .collect();
        if let Some(id) = grant
            .existing_subnet_ids
            .iter()
            .find(|id| !updated.contains(*id))
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "Subnet {id} cannot be adopted by grant {}",
                grant.id
            )));
        }
    }
    if !grant.existing_vpc_prefix_ids.is_empty() {
        let sql = "UPDATE network_vpc_prefixes vp SET provider_ip_block_id = g.id
            FROM provider_ip_blocks g JOIN provider_ip_blocks root ON root.parent_id IS NULL AND g.prefix <<= root.prefix, vpcs v
            WHERE g.id = $1 AND vp.vpc_id = v.id AND vp.id = ANY($2)
              AND vp.prefix <<= g.prefix AND v.organization_id = g.tenant_organization_id
              AND (vp.provider_ip_block_id IS NULL OR vp.provider_ip_block_id = g.id)
              AND (root.site_prefix_id IS NULL OR vp.site_prefix_id IS NULL OR root.site_prefix_id = vp.site_prefix_id)
              AND NOT EXISTS (SELECT 1 FROM site_prefixes sp WHERE sp.id = vp.site_prefix_id AND sp.authority = 'tenant_managed')
              AND NOT EXISTS (SELECT 1 FROM provider_ip_blocks child WHERE child.parent_id = g.id AND child.prefix && vp.prefix) RETURNING vp.id";
        let updated: HashSet<VpcPrefixId> = sqlx::query_scalar(sql)
            .bind(grant.id)
            .bind(&grant.existing_vpc_prefix_ids)
            .fetch_all(conn)
            .await
            .map_err(|e| DatabaseError::query(sql, e))?
            .into_iter()
            .collect();
        if let Some(id) = grant
            .existing_vpc_prefix_ids
            .iter()
            .find(|id| !updated.contains(*id))
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "VPC Prefix {id} cannot be adopted by grant {}",
                grant.id
            )));
        }
    }
    Ok(())
}

// Import describes the current retained CIDR. Create replays the original request,
// including its selector kind when Core saw the original create.
fn selection_matches(
    block: &ProviderIpBlock,
    selection: PrefixSelection,
    admission: Admission,
) -> bool {
    if admission == Admission::Retained {
        return matches!(selection, PrefixSelection::Exact(prefix) if prefix == block.prefix);
    }
    let Some(initial) = block.initial_prefix else {
        return false;
    };
    match selection {
        PrefixSelection::Length(length) => {
            block.selected_by_length != Some(false) && initial.prefix() == length
        }
        PrefixSelection::Exact(prefix) => {
            block.selected_by_length != Some(true) && initial == prefix
        }
    }
}

async fn persist_allocation(
    conn: &mut PgConnection,
    request: &AllocationRequest,
    admission: Admission,
) -> DatabaseResult<Vec<ProviderIpBlock>> {
    let allocation = request.id;
    let tenant = request.tenant.as_str();
    let grants = &request.grants;
    let ids = find_ids(&mut *conn, None, Some(allocation), None, None).await?;
    if !ids.is_empty() {
        let mut existing = find_by_ids(&mut *conn, &ids).await?;
        if existing.len() != grants.len()
            || !grants.iter().all(|r| {
                existing.iter().any(|b| {
                    b.id == r.id
                        && b.parent_id == Some(r.source_id)
                        && b.allocation_constraint_id == Some(r.constraint_id)
                        && (r.constraint_type.is_none()
                            || b.constraint_type == r.constraint_type
                            || b.constraint_type.is_none())
                        && b.tenant_organization_id.as_deref() == Some(tenant)
                        && selection_matches(b, r.selection, admission)
                })
            })
        {
            return Err(DatabaseError::FailedPrecondition(format!(
                "provider IP allocation {allocation} conflicts with the persisted grants"
            )));
        }
        // A retry can reach a newer Core replica after an older writer omitted the type.
        for row in &mut existing {
            if row.constraint_type.is_none()
                && let Some(ty) = grants
                    .iter()
                    .find(|r| r.id == row.id)
                    .and_then(|r| r.constraint_type)
            {
                let sql = "UPDATE provider_ip_blocks SET constraint_type = $2 WHERE id = $1";
                sqlx::query(sql)
                    .bind(row.id)
                    .bind(ty)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| DatabaseError::query(sql, e))?;
                row.constraint_type = Some(ty);
            }
        }
        return Ok(existing);
    }
    if crate::tenant::find(tenant, false, conn).await?.is_none() {
        return Err(DatabaseError::NotFoundError {
            kind: "tenant",
            id: tenant.into(),
        });
    }
    for grant in grants {
        create_grant(conn, allocation, tenant, grant, admission).await?;
    }
    let ids = grants.iter().map(|r| r.id).collect::<Vec<_>>();
    find_by_ids(conn, &ids).await
}

/// Reserve unoccupied space for every requested grant in the caller's transaction.
/// A retry with the same Allocation and grants returns their stable identities and current CIDRs.
pub async fn create_allocation(
    conn: &mut PgConnection,
    request: &AllocationRequest,
) -> DatabaseResult<Vec<ProviderIpBlock>> {
    persist_allocation(conn, request, Admission::New).await
}

/// Restore complete Allocations in parent-before-child order in the caller's transaction.
/// Register supplied sources before their grants under the same lock.
/// Supply exact CIDRs and original REST child IDs. Binding fails if a listed child
/// belongs to another tenant or falls outside the grant's undelegated space.
pub async fn import_allocations(
    conn: &mut PgConnection,
    requests: &[AllocationRequest],
    sources: &[SourceRegistration],
) -> DatabaseResult<Vec<ProviderIpBlock>> {
    for source in sources {
        persist_source(conn, source, Admission::Retained).await?;
    }
    let mut rows = Vec::new();
    for r in requests {
        rows.extend(persist_allocation(conn, r, Admission::Retained).await?);
    }
    for grant in requests.iter().flat_map(|r| &r.grants) {
        adopt_consumers(conn, grant).await?;
    }
    Ok(rows)
}

async fn require_unused(conn: impl DbReader<'_>, grant: &ProviderIpBlock) -> DatabaseResult<()> {
    let sql = "SELECT EXISTS (SELECT 1 FROM provider_ip_blocks WHERE parent_id = $1)
        OR EXISTS (SELECT 1 FROM network_prefixes WHERE provider_ip_block_id = $1)
        OR EXISTS (SELECT 1 FROM network_vpc_prefixes WHERE provider_ip_block_id = $1)";
    let used: bool = sqlx::query_scalar(sql)
        .bind(grant.id)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?;
    if used {
        return Err(DatabaseError::FailedPrecondition(format!(
            "provider IP block {} still has dependent resources",
            grant.id
        )));
    }
    Ok(())
}

/// Change an unused tenant grant to a free prefix of the requested length.
/// A retry at the current length returns the grant. A change requires the expected CIDR.
pub async fn resize(
    conn: &mut PgConnection,
    id: Uuid,
    tenant: &str,
    expected: IpNetwork,
    length: u8,
) -> DatabaseResult<ProviderIpBlock> {
    let grant = block(&mut *conn, id).await?;
    let parent = grant
        .parent_id
        .filter(|_| grant.tenant_organization_id.as_deref() == Some(tenant))
        .ok_or_else(|| {
            DatabaseError::FailedPrecondition("grant does not belong to the tenant".into())
        })?;
    if grant.prefix.prefix() == length {
        return Ok(grant);
    }
    if grant.prefix != expected {
        return Err(DatabaseError::ConcurrentModificationError(
            "provider IP block",
            expected.to_string(),
        ));
    }
    require_unused(&mut *conn, &grant).await?;
    let source = block(&mut *conn, parent).await?;
    check_site_prefix(
        conn,
        source.root_site_prefix_id,
        source.root_prefix,
        Admission::New,
    )
    .await?;
    let mut used = child_prefixes(&mut *conn, parent, Some(id)).await?;
    used.extend(occupied_prefixes(&mut *conn, source.prefix, Admission::New, &[]).await?);
    let prefix = select(source.prefix, PrefixSelection::Length(length), used)?;
    let sql = "UPDATE provider_ip_blocks SET prefix = $2 WHERE id = $1";
    sqlx::query(sql)
        .bind(id)
        .bind(prefix)
        .execute(&mut *conn)
        .await
        .map_err(|e| write_error(sql, id, prefix, e))?;
    block(&mut *conn, id).await
}

/// Release all grants of the named tenant's Allocation once every grant is unused.
/// Replaying deletion after release succeeds.
pub async fn delete_allocation(
    conn: &mut PgConnection,
    allocation: Uuid,
    tenant: &str,
) -> DatabaseResult<()> {
    let ids = find_ids(&mut *conn, None, Some(allocation), None, None).await?;
    for grant in find_by_ids(&mut *conn, &ids).await? {
        if grant.tenant_organization_id.as_deref() != Some(tenant) {
            return Err(DatabaseError::FailedPrecondition(
                "allocation does not belong to the tenant".into(),
            ));
        }
        require_unused(&mut *conn, &grant).await?;
    }
    let sql = "DELETE FROM provider_ip_blocks WHERE allocation_id = $1";
    sqlx::query(sql)
        .bind(allocation)
        .execute(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?;
    Ok(())
}

/// Fabric admission inputs used by the corresponding create handler.
#[derive(Clone, Copy)]
pub struct AllocationFabric<'a> {
    /// Empty disables the local allowlist for direct and rootless resources.
    pub configured: &'a [IpNetwork],
    /// Whether a resource must have persisted Ready operator coverage.
    pub require_operator_root: bool,
}

/// Only automatic selection may skip inadmissible space. Exact requests retain
/// their requested CIDR and go through the resource's ordinary admission checks.
#[derive(Clone, Copy)]
pub enum GrantPrefixSelection<'a> {
    Ipv4Subnet(u8, AllocationFabric<'a>),
    VpcPrefix(u8, AllocationFabric<'a>),
    Exact(IpNetwork),
}

fn network_prefix(net: IpNetwork) -> DatabaseResult<IpPrefix> {
    IpPrefix::try_from((net.network(), net.prefix()))
        .map_err(|e| DatabaseError::internal(e.to_string()))
}

fn networks(set: &IpSet) -> impl Iterator<Item = IpNetwork> {
    set.get_prefixes().into_iter().map(|p| match p {
        IpPrefix::V4(v4) => IpNetwork::V4(v4.into()),
        IpPrefix::V6(v6) => IpNetwork::V6(v6.into()),
    })
}

/// Exclude whole CIDR ranges so an IPv6 grant never needs a per-candidate scan.
/// Only roots wide enough to contain a requested prefix affect its admission.
async fn ineligible_space(
    conn: &mut PgConnection,
    grant: &ProviderIpBlock,
    owner: Option<&str>,
    selection: GrantPrefixSelection<'_>,
) -> DatabaseResult<IpSet> {
    let (length, fabric) = match selection {
        GrantPrefixSelection::Ipv4Subnet(length, fabric)
        | GrantPrefixSelection::VpcPrefix(length, fabric) => (length, fabric),
        GrantPrefixSelection::Exact(_) => return Ok(IpSet::new_empty()),
    };
    let subnet = matches!(selection, GrantPrefixSelection::Ipv4Subnet(..));
    if !subnet && grant.root_site_prefix_id.is_some() {
        // The grant supplies an explicit operator parent, already checked for readiness.
        return Ok(IpSet::new_empty());
    }
    let grant_range = network_prefix(grant.prefix)?;
    let mut outside_fabric = IpSet::new_empty();
    if !fabric.configured.is_empty() {
        outside_fabric.add(grant_range);
        for net in fabric
            .configured
            .iter()
            .filter(|net| net.prefix() <= length)
        {
            outside_fabric.remove(&network_prefix(*net)?);
        }
    }
    if subnet && (!fabric.require_operator_root || grant.root_site_prefix_id.is_some()) {
        return Ok(outside_fabric);
    }
    let mut excluded = IpSet::new_empty();
    let mut uncovered = if fabric.require_operator_root {
        if subnet {
            excluded = outside_fabric;
        }
        IpSet::from(grant_range)
    } else {
        outside_fabric
    };

    crate::site_prefix::lock_operator_managed_site_prefix_attachments(conn).await?;
    let rootless_owner = owner.filter(|_| !subnet && !fabric.require_operator_root);
    if let Some(tenant) = rootless_owner {
        crate::site_prefix::lock_tenant_site_prefix_attachments(tenant, conn).await?;
    }
    // Process tenant ranges first: they forbid rootless attachment but an
    // operator parent takes precedence. Broad operator parents precede nested ones.
    let sql = "SELECT prefix, authority, lifecycle_state FROM site_prefixes
        WHERE prefix && $1 AND masklen(prefix) <= $2
          AND (authority = $3 OR tenant_organization_id = $4)
        ORDER BY (authority = $3), masklen(prefix), id";
    let roots: Vec<(IpNetwork, SitePrefixAuthority, SitePrefixLifecycleState)> =
        sqlx::query_as(sql)
            .bind(grant.prefix)
            .bind(i32::from(length))
            .bind(SitePrefixAuthority::OperatorManaged)
            .bind(rootless_owner)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| DatabaseError::query(sql, e))?;
    let mut operator_ranges = IpSet::new_empty();
    for (range, authority, state) in roots {
        let prefix = network_prefix(range)?;
        if authority == SitePrefixAuthority::TenantManaged {
            uncovered.add(prefix);
            continue;
        }
        if state == SitePrefixLifecycleState::Ready {
            uncovered.remove(&prefix);
        }
        // A direct Subnet needs any Ready parent. An implicit VPC Prefix
        // must have exactly one matching operator parent and it must be Ready.
        if !subnet {
            if state != SitePrefixLifecycleState::Ready || operator_ranges.contains(prefix) {
                excluded.add(prefix);
            }
            operator_ranges.add(prefix);
        }
    }
    for prefix in uncovered.get_prefixes() {
        excluded.add(prefix);
    }
    Ok(excluded)
}

/// Choose space while the caller holds the overlap lock through resource persistence.
/// For a length request, distinguish occupied capacity from free space that
/// cannot be admitted by the fabric or attached to an eligible SitePrefix.
pub async fn select_for_vpc(
    conn: &mut PgConnection,
    grant_id: Uuid,
    vpc: VpcId,
    selection: GrantPrefixSelection<'_>,
) -> DatabaseResult<(IpNetwork, Option<SitePrefixId>)> {
    select_for_vpc_with_adoption(conn, grant_id, vpc, selection, &[]).await
}

async fn select_for_vpc_with_adoption(
    conn: &mut PgConnection,
    grant_id: Uuid,
    vpc: VpcId,
    selection: GrantPrefixSelection<'_>,
    adopted: &[NetworkPrefixId],
) -> DatabaseResult<(IpNetwork, Option<SitePrefixId>)> {
    let grant = block(&mut *conn, grant_id).await?;
    if grant.parent_id.is_none() {
        return Err(DatabaseError::InvalidArgument(
            "expected a tenant IP grant".into(),
        ));
    }
    let sql = "SELECT organization_id FROM vpcs WHERE id = $1 AND deleted IS NULL";
    let owner: Option<String> = sqlx::query_scalar(sql)
        .bind(vpc)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "vpc",
            id: vpc.to_string(),
        })?;
    if owner != grant.tenant_organization_id {
        return Err(DatabaseError::FailedPrecondition(
            "VPC and grant must belong to the same tenant".into(),
        ));
    }
    let request = match selection {
        GrantPrefixSelection::Ipv4Subnet(..) if grant.prefix.is_ipv6() => {
            return Err(DatabaseError::InvalidArgument(
                "a provider Subnet requires an IPv4 grant".into(),
            ));
        }
        GrantPrefixSelection::Ipv4Subnet(length, _)
        | GrantPrefixSelection::VpcPrefix(length, _) => PrefixSelection::Length(length),
        GrantPrefixSelection::Exact(prefix) => PrefixSelection::Exact(prefix),
    };
    check_site_prefix(
        conn,
        grant.root_site_prefix_id,
        grant.root_prefix,
        Admission::New,
    )
    .await?;
    let mut used = child_prefixes(&mut *conn, grant.id, None).await?;
    used.extend(occupied_prefixes(&mut *conn, grant.prefix, Admission::New, adopted).await?);
    if let PrefixSelection::Length(length) = request {
        let excluded = ineligible_space(conn, &grant, owner.as_deref(), selection).await?;
        if excluded.contains(network_prefix(grant.prefix)?) {
            // Preserve invalid-length and physical exhaustion errors before
            // reporting that otherwise free space cannot be admitted.
            select(grant.prefix, request, used)?;
            return Err(DatabaseError::FailedPrecondition(format!(
                "grant {} has no eligible /{length} prefix under the site fabric and SitePrefix admission rules",
                grant.id
            )));
        }
        used.extend(networks(&excluded));
    }
    Ok((
        select(grant.prefix, request, used)?,
        grant.root_site_prefix_id,
    ))
}

async fn grants_for_explicit_prefix(
    conn: impl DbReader<'_>,
    prefix: IpNetwork,
) -> DatabaseResult<Vec<Uuid>> {
    // The deepest grant containing the request accounts for its own delegated space.
    // If no grant contains the request, report the top-level grants it crosses.
    let sql = "SELECT b.id FROM provider_ip_blocks b
        JOIN provider_ip_blocks parent ON parent.id = b.parent_id
        WHERE b.prefix && $1 AND (parent.parent_id IS NULL OR b.prefix >>= $1)
        AND NOT EXISTS (SELECT 1 FROM provider_ip_blocks child WHERE child.parent_id = b.id AND child.prefix >>= $1)";
    sqlx::query_scalar(sql)
        .bind(prefix)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(sql, e))
}

/// Legacy explicit-CIDR writers participate once a grant covers their space.
/// Without an eligible VPC, any overlap with a grant is rejected.
/// A wrapping VPC prefix may retain direct Subnets accepted by its own adoption checks.
pub async fn grant_for_prefix(
    conn: &mut PgConnection,
    eligible_vpc: Option<VpcId>,
    prefix: IpNetwork,
    adopted: &[NetworkPrefixId],
) -> DatabaseResult<Option<(Uuid, Option<SitePrefixId>)>> {
    let ids = grants_for_explicit_prefix(&mut *conn, prefix).await?;
    match (ids.as_slice(), eligible_vpc) {
        ([], _) => Ok(None),
        (_, None) => Err(DatabaseError::FailedPrecondition(format!(
            "prefix {prefix} overlaps a provider grant"
        ))),
        ([id], Some(vpc)) => {
            let (_, site_prefix) = select_for_vpc_with_adoption(
                conn,
                *id,
                vpc,
                GrantPrefixSelection::Exact(prefix),
                adopted,
            )
            .await?;
            Ok(Some((*id, site_prefix)))
        }
        _ => Err(DatabaseError::FailedPrecondition(
            "prefix crosses provider grants".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[crate::sqlx_test]
    async fn binding_a_missing_provider_consumer_identifies_the_prefix(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        let mut conn = pool.acquire().await?;
        let grant = Uuid::new_v4();
        let segment = NetworkPrefixId::new();
        let vpc = VpcPrefixId::new();
        for (result, expected_id) in [
            (
                bind_segment_prefix(&mut conn, segment, grant).await,
                segment.to_string(),
            ),
            (
                bind_vpc_prefix(&mut conn, vpc, grant).await,
                vpc.to_string(),
            ),
        ] {
            assert!(
                matches!(result, Err(DatabaseError::NotFoundError { id, .. }) if id == expected_id)
            );
        }
        Ok(())
    }
}
