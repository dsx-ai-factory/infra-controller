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
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr};
use std::str::FromStr;
use std::time::Duration;

use ::rpc::forge as rpc;
use carbide_resource_pool::{
    Allocation, FOREGROUND_ATTACHMENT_TIMEOUT, ResourcePoolBackendError, ResourcePoolRegistryError,
    database_transaction,
};
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use db::resource_pool::ResourcePoolDatabaseError;
use db::vpc::VpcRowLock;
use db::{DatabaseError, ObjectColumnFilter, network_segment};
use ipnetwork::IpNetwork;
use model::network_prefix::NewNetworkPrefix;
use model::network_segment::{
    NetworkSegment, NetworkSegmentControllerState, NetworkSegmentSearchConfig, NetworkSegmentType,
    NewNetworkSegment, VLAN_ALLOCATION_SLOT, VNI_ALLOCATION_SLOT,
};
use model::resource_pool::{OwnerType, ResourcePool, ValueType};
use model::site_prefix::SitePrefixLifecycleState;
use model::vpc::VpcVirtualizationTypeCapabilities;
use sqlx::PgConnection;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::api::{Api, log_request_data};
use crate::{CarbideError, CarbideResult};

pub(crate) async fn find_ids(
    api: &Api,
    request: Request<rpc::NetworkSegmentSearchFilter>,
) -> Result<Response<rpc::NetworkSegmentIdList>, Status> {
    log_request_data(&request);

    let filter: model::network_segment::NetworkSegmentSearchFilter = request.into_inner().into();

    let network_segments_ids =
        db::network_segment::find_ids(&api.database_connection, filter).await?;

    Ok(Response::new(rpc::NetworkSegmentIdList {
        network_segments_ids,
    }))
}

pub(crate) async fn find_by_ids(
    api: &Api,
    request: Request<rpc::NetworkSegmentsByIdsRequest>,
) -> Result<Response<rpc::NetworkSegmentList>, Status> {
    log_request_data(&request);
    let rpc::NetworkSegmentsByIdsRequest {
        network_segments_ids,
        include_history,
        include_num_free_ips,
        ..
    } = request.into_inner();

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if network_segments_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if network_segments_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let segments = db::network_segment::find_by(
        &mut api.db_reader(),
        ObjectColumnFilter::List(network_segment::IdColumn, &network_segments_ids),
        NetworkSegmentSearchConfig {
            include_history,
            include_num_free_ips,
        },
    )
    .await?;

    let mut result = Vec::with_capacity(segments.len());
    for seg in segments {
        result.push(seg.into());
    }
    Ok(Response::new(rpc::NetworkSegmentList {
        network_segments: result,
    }))
}

/// Rejects direct prefixes that conflict with a scoped VPC prefix. Supplying
/// `vpc_id` also rejects global parents for RPC creation and attachment.
/// Bootstrap omits it to preserve configured networks over global parents.
/// Stored scoped prefixes remain protected even when overlap is disabled.
///
/// The caller holds the overlap transaction lock from this probe through the
/// `NetworkSegment` write, so another participating `VpcPrefix` request cannot
/// commit between them.
async fn reject_vpc_prefix_overlaps(
    txn: &mut PgConnection,
    prefixes: &[IpNetwork],
    vpc_id: Option<VpcId>,
) -> CarbideResult<()> {
    for prefix in prefixes {
        if db::vpc_prefix::probe(*prefix, &mut *txn)
            .await?
            .iter()
            .any(|overlap| vpc_id.is_some() || overlap.overlap_vpc_id.is_some())
        {
            return Err(super::tenant_prefix_overlap::overlap_error());
        }
    }
    Ok(())
}

pub(crate) async fn create(
    api: &Api,
    request: Request<rpc::NetworkSegmentCreationRequest>,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    crate::api::log_request_data(&request);

    let request = request.into_inner();
    let requested_id = request.id;
    let segment = parse_creation(api, request)?;
    let txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    create_segment(api, txn, segment, requested_id, None).await
}

pub(super) struct SubnetGrant {
    pub(super) id: uuid::Uuid,
    pub(super) length: u8,
    pub(super) reserve_first: i32,
}

async fn select_granted_prefix(
    api: &Api,
    txn: &mut PgConnection,
    grant: &SubnetGrant,
    vpc: Option<VpcId>,
) -> CarbideResult<rpc::NetworkPrefix> {
    let vpc = vpc.ok_or(CarbideError::MissingArgument("vpc_id"))?;
    let (prefix, _) = db::provider_ip_block::select_for_vpc(
        txn,
        grant.id,
        vpc,
        db::provider_ip_block::GrantPrefixSelection::Ipv4Subnet(
            grant.length,
            super::provider_ip_block::allocation_fabric(api),
        ),
    )
    .await?;
    let gateway = prefix.iter().nth(1).ok_or_else(|| {
        CarbideError::InvalidArgument("subnet prefix has no gateway address".into())
    })?;
    Ok(rpc::NetworkPrefix {
        prefix: prefix.to_string(),
        gateway: Some(gateway.to_string()),
        reserve_first: grant.reserve_first,
        ..Default::default()
    })
}

pub(super) async fn create_with_grant(
    api: &Api,
    mut request: rpc::NetworkSegmentCreationRequest,
    grant: SubnetGrant,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    let requested_id = request.id;
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    ensure_requested_id_available(&mut txn, requested_id).await?;
    request
        .prefixes
        .push(select_granted_prefix(api, &mut txn, &grant, request.vpc_id).await?);
    let segment = parse_creation(api, request)?;
    create_segment(api, txn, segment, requested_id, Some(grant)).await
}

async fn create_segment(
    api: &Api,
    mut txn: db::Transaction<'_>,
    mut new_network_segment: NewNetworkSegment,
    requested_id: Option<NetworkSegmentId>,
    grant: Option<SubnetGrant>,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    let requires_external_preparation =
        SegmentAllocations::requires_external_preparation(api, new_network_segment.segment_type);
    // Admission uses the usual database connection and lock waits. The provider
    // deadline starts after this check, when a reservation can exist.
    let admission =
        validate_creation(api, &mut txn, &new_network_segment, VpcRowLock::None).await?;
    if grant.is_none() {
        ensure_requested_id_available(&mut txn, requested_id).await?;
    }
    let (native_txn, allocations) = if requires_external_preparation {
        txn.commit().await?;
        let allocations =
            match SegmentAllocations::prepare_external(api, &new_network_segment).await {
                Ok(allocations) => allocations,
                Err(failure) => {
                    return Err(failure
                        .into_create_status(
                            api,
                            requested_id,
                            grant.is_none().then_some(&new_network_segment),
                        )
                        .await);
                }
            };
        (None, allocations)
    } else {
        (
            Some(txn),
            SegmentAllocations::entity_transaction(&new_network_segment),
        )
    };
    let segment_id = new_network_segment.id;
    let mut committing = false;
    let completion = async {
        let (mut txn, admission) = match native_txn {
            Some(txn) => (txn, admission),
            None => {
                let mut txn = database_transaction(&api.database_connection).await?;
                db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
                // External VLAN/VNI preparation releases admission locks. Select
                // again in the transaction that will persist the segment.
                if let Some(grant) = &grant {
                    ensure_requested_id_available(&mut txn, requested_id).await?;
                    let prefix =
                        select_granted_prefix(api, &mut txn, grant, new_network_segment.vpc_id)
                            .await?;
                    new_network_segment.prefixes = vec![prefix.try_into()?];
                }
                let admission =
                    validate_creation(api, &mut txn, &new_network_segment, VpcRowLock::Mutation)
                        .await?;
                if grant.is_none() {
                    ensure_requested_id_available(&mut txn, requested_id).await?;
                }
                (txn, admission)
            }
        };
        let network_segment = save_validated_segment(
            api,
            &mut txn,
            new_network_segment,
            false,
            admission,
            &allocations,
        )
        .await?;
        let prefixes = network_segment
            .prefixes
            .iter()
            .map(|prefix| prefix.prefix)
            .collect::<Vec<_>>();
        db::dns::ensure_reverse_zones(&prefixes, &mut txn).await?;
        committing = true;
        txn.commit().await?;
        Ok::<_, CarbideError>(network_segment)
    };
    let result = if requires_external_preparation {
        allocations.complete(api, completion).await
    } else {
        completion.await
    };
    match result {
        Ok(segment) => Ok(Response::new(segment.into())),
        Err(error) => {
            allocations.cancel(api).await;
            let mut status = Status::from(error);
            if requested_id.is_none()
                && (committing
                    || matches!(
                        status.code(),
                        tonic::Code::DeadlineExceeded | tonic::Code::Cancelled
                    ))
            {
                // A commit can finish after the RPC is interrupted. Give the caller the ID
                // it otherwise receives only in a successful create response.
                let mitigation = format!(
                    "Check whether network segment {segment_id} was created before retrying. Use this same segment ID if you retry."
                );
                crate::errors::insert_ascii_metadata(
                    &mut status,
                    "nico-error-mitigation",
                    &mitigation,
                );
            }
            Err(status)
        }
    }
}

/// Bound connection acquisition and SQL together when completing a provider-backed create.
pub(crate) async fn segment_sql_until<T>(
    api: &Api,
    deadline: Instant,
    operation: &'static str,
    sql: impl Future<Output = CarbideResult<T>>,
) -> CarbideResult<T> {
    match api
        .cancel_token
        .run_until_cancelled(tokio::time::timeout_at(deadline, sql))
        .await
    {
        Some(Ok(Err(error))) if error.pg_sqlstate().as_deref() == Some("57014") => {
            // PostgreSQL uses the same code for a statement timeout and an operator cancellation.
            tracing::warn!(operation, %error, "PostgreSQL cancelled the segment database operation");
            Err(ResourcePoolBackendError::DeadlineExceeded { operation }.into())
        }
        Some(Ok(result)) => result,
        Some(Err(_)) => Err(ResourcePoolBackendError::DeadlineExceeded { operation }.into()),
        None => Err(ResourcePoolBackendError::Cancelled { operation }.into()),
    }
}

/// A caller-supplied ID identifies a duplicate only once its segment has committed.
async fn ensure_requested_id_available(
    txn: &mut db::Transaction<'_>,
    requested_id: Option<NetworkSegmentId>,
) -> CarbideResult<()> {
    if let Some(id) = requested_id
        && db::network_segment::segment_id_exists(txn.as_mut(), id).await?
    {
        return Err(CarbideError::AlreadyFoundError {
            kind: "NetworkSegment",
            id: id.to_string(),
        });
    }
    Ok(())
}

struct SegmentAdmission {
    allocate_svi_ip: bool,
    grants: HashMap<IpNetwork, uuid::Uuid>,
}

fn parse_creation(
    api: &Api,
    request: rpc::NetworkSegmentCreationRequest,
) -> CarbideResult<NewNetworkSegment> {
    let ns = NewNetworkSegment::try_from(request)?;
    // Only actual ::Tenant segments need to be contained within site
    // fabric prefixes. ::HostInband segments (which, yes, are also part
    // of `is_tenant()` for binding rules) are underlay networks not
    // part of the overlay/site fabric prefixes, exist before VPCs, and
    // can exist without ever needing to be associated with a VPC.
    if ns.segment_type == NetworkSegmentType::Tenant
        && let Some(site_fabric_prefixes) = api.eth_data.site_fabric_prefixes.as_ref()
    {
        let segment_prefixes: Vec<_> = ns.prefixes.iter().map(|np| np.prefix).collect();

        let uncontained_prefixes: Vec<_> = segment_prefixes
            .into_iter()
            .filter(|segment_prefix| !site_fabric_prefixes.contains(*segment_prefix))
            .collect();

        // Anything in uncontained_prefixes did not match any of our
        // site fabric prefixes, and if we allowed it to be used then VPC
        // isolation would not function properly for traffic addressed to
        // that prefix.
        if !uncontained_prefixes.is_empty() {
            let uncontained_prefixes = itertools::join(uncontained_prefixes, ", ");
            let msg = format!(
                "One or more requested network segment prefixes were not contained \
                        within the configured site fabric prefixes: {uncontained_prefixes}"
            );
            return Err(CarbideError::InvalidArgument(msg));
        }
    }

    for prefix in &ns.prefixes {
        if let Some(gateway) = prefix.gateway {
            validate_gateway(prefix.prefix, gateway)?;
        }
    }
    Ok(ns)
}

/// Check public VPC, SitePrefix, and persistence rules under the overlap lock.
async fn validate_creation(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    ns: &NewNetworkSegment,
    row_lock: VpcRowLock,
) -> CarbideResult<SegmentAdmission> {
    if ns.segment_type == NetworkSegmentType::Tenant
        && !api.runtime_config.site_fabric_prefixes.is_empty()
    {
        // A rolling config change can retire a root still present in this
        // replica's allowlist. Lock its persisted coverage through insertion.
        db::site_prefix::lock_operator_managed_site_prefix_attachments(txn).await?;
        for prefix in &ns.prefixes {
            let roots = db::site_prefix::find_legacy_operator_managed_for_vpc_prefix_attachment(
                txn,
                prefix.prefix,
            )
            .await?;
            if !roots
                .iter()
                .any(|root| root.status.lifecycle_state == SitePrefixLifecycleState::Ready)
            {
                return Err(CarbideError::FailedPrecondition(format!(
                    "the network prefix {} has no ready containing operator-managed SitePrefix",
                    prefix.prefix
                )));
            }
        }
    }

    let allocate_svi_ip = if let Some(vpc_id) = ns.vpc_id {
        let vpcs = db::vpc::find_by_with_lock(
            txn,
            ObjectColumnFilter::One(db::vpc::IdColumn, &vpc_id),
            row_lock,
        )
        .await?;

        let vpc = vpcs
            .first()
            .ok_or_else(|| CarbideError::internal(format!("VPC ID: {vpc_id} not found")))?;

        let virtualization_type = vpc.config.network_virtualization_type;

        // Segment compatibility (segment-type binding + IPv6 support)
        // and SVI allocation are both expressed as capability checks
        // on the VPC's virtualization type; see `model::vpc::capability`.
        virtualization_type
            .ensure_supports_segment(ns)
            .map_err(CarbideError::from)?;
        virtualization_type.allocates_svi_for(ns)
    } else {
        false
    };

    if let Some(vpc_id) = ns.vpc_id {
        let prefixes = ns
            .prefixes
            .iter()
            .map(|prefix| prefix.prefix)
            .collect::<Vec<_>>();
        reject_vpc_prefix_overlaps(txn, &prefixes, Some(vpc_id)).await?;
    }

    let grants = validate_segment_persistence(txn, ns).await?;
    Ok(SegmentAdmission {
        allocate_svi_ip,
        grants,
    })
}

/// The database accepts a supplied gateway only strictly inside an IPv4 prefix.
/// Create allows an omitted gateway. Add-prefix requires one for IPv4.
fn validate_gateway(prefix: IpNetwork, gateway: IpAddr) -> CarbideResult<()> {
    if !prefix.is_ipv4() {
        return Err(CarbideError::InvalidArgument(
            "gateway is not accepted for an IPv6 prefix".into(),
        ));
    }
    if prefix.prefix() == 32 || !prefix.contains(gateway) {
        return Err(CarbideError::InvalidArgument(
            "an IPv4 prefix requires an IPv4 gateway within the prefix".into(),
        ));
    }
    Ok(())
}

/// Checks CIDR syntax, reservation and gateway/relay fields before opening a
/// transaction. Stored-family, eligibility and overlap checks use `lock_checks`.
fn parse_added_prefix(
    request: &rpc::AddNetworkSegmentPrefixRequest,
) -> CarbideResult<NewNetworkPrefix> {
    if !request
        .prefix
        .split_once('/')
        .is_some_and(|(_, length)| length.parse::<u8>().is_ok())
    {
        return Err(CarbideError::InvalidArgument(
            "prefix CIDR requires an explicit numeric prefix length".to_string(),
        ));
    }
    let prefix: IpNetwork = request.prefix.parse().map_err(|_| {
        CarbideError::InvalidArgument(format!("invalid prefix CIDR: {}", request.prefix))
    })?;
    if prefix.ip() != prefix.network() {
        return Err(CarbideError::InvalidArgument(
            "prefix must not have host bits set".to_string(),
        ));
    }
    // An added IPv4 prefix requires a gateway, which cannot fit inside a /32.
    if prefix.is_ipv4() && prefix.prefix() == 32 {
        return Err(CarbideError::InvalidArgument(
            "an IPv4 prefix must be shorter than /32 to contain its gateway".to_string(),
        ));
    }
    if request.reserve_first < 0 {
        return Err(CarbideError::InvalidArgument(
            "reserve_first must be non-negative".to_string(),
        ));
    }
    let gateway: Option<IpAddr> = request
        .gateway
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(|_| CarbideError::InvalidArgument("invalid gateway address".to_string()))?;
    match gateway {
        Some(address) => validate_gateway(prefix, address)?,
        None if prefix.is_ipv4() => {
            return Err(CarbideError::InvalidArgument(
                "an IPv4 prefix requires an IPv4 gateway within the prefix".to_owned(),
            ));
        }
        None => {}
    }
    // DHCP advertises this as the client router. /31 point-to-point links use
    // both endpoints, but ordinary IPv4 networks cannot use either as a gateway.
    if prefix.is_ipv4()
        && prefix.prefix() < 31
        && gateway
            .is_some_and(|address| address == prefix.network() || address == prefix.broadcast())
    {
        return Err(CarbideError::InvalidArgument(
            "an IPv4 gateway must not be the network or broadcast address".to_string(),
        ));
    }
    let dhcpv6_link_address = request
        .dhcpv6_link_address
        .as_deref()
        .map(|address| address.parse::<Ipv6Addr>())
        .transpose()
        .map_err(|_| {
            CarbideError::InvalidArgument("dhcpv6_link_address must be an IPv6 address".to_string())
        })?
        .map(IpAddr::V6);
    if prefix.is_ipv4() && dhcpv6_link_address.is_some() {
        return Err(CarbideError::InvalidArgument(
            "dhcpv6_link_address requires an IPv6 prefix".to_string(),
        ));
    }
    Ok(NewNetworkPrefix {
        prefix,
        gateway,
        dhcpv6_link_address,
        num_reserved: request.reserve_first,
    })
}

/// Adds one missing family without recreating an occupied underlay. Prefix,
/// version and reverse DNS share the final commit; exact retries do not write.
pub(crate) async fn add_prefix(
    api: &Api,
    request: Request<rpc::AddNetworkSegmentPrefixRequest>,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    log_request_data(&request);
    let request = request.into_inner();
    let segment_id = request
        .network_segment_id
        .ok_or(CarbideError::MissingArgument("network_segment_id"))?;
    let prefix = parse_added_prefix(&request)?;
    let mut txn = api.txn_begin().await?;
    // Read only after `lock_checks`: another prefix writer must not commit an
    // overlap between the probe and insert, or leave this request a stale family.
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    let segment = db::network_segment::find_by(
        &mut txn,
        ObjectColumnFilter::One(network_segment::IdColumn, &segment_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "network segment",
        id: segment_id.to_string(),
    })?;
    // A known, deleted target is an unsupported mutation, not an unknown ID.
    if segment.is_marked_as_deleted() {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment {segment_id} is deleted; a live segment is required"
        ))
        .into());
    }
    if segment.config.segment_type != NetworkSegmentType::Underlay {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment {segment_id} has type {:?}; underlay is required",
            segment.config.segment_type
        ))
        .into());
    }
    if let Some(vpc_id) = segment.config.vpc_id {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment {segment_id} is attached to VPC {vpc_id}; an unattached segment is required"
        ))
        .into());
    }
    if segment.status.controller_state.value != NetworkSegmentControllerState::Ready {
        return Err(CarbideError::FailedPrecondition(format!(
            "network segment {segment_id} has state {:?}; ready is required",
            segment.status.controller_state.value
        ))
        .into());
    }
    if let Some(existing) = segment
        .prefixes
        .iter()
        .find(|existing| existing.prefix.is_ipv4() == prefix.prefix.is_ipv4())
    {
        if existing.prefix == prefix.prefix
            && existing.gateway == prefix.gateway
            && existing.num_reserved == prefix.num_reserved
            && existing.dhcpv6_link_address == prefix.dhcpv6_link_address
        {
            // A lost successful reply must be safe to retry without another
            // version increment or a second prefix.
            txn.commit().await?;
            return Ok(Response::new(segment.into()));
        }
        return Err(CarbideError::FailedPrecondition(
            "network segment already has a different prefix or settings for this family"
                .to_string(),
        )
        .into());
    }
    if segment.prefixes.len() != 1 {
        return Err(CarbideError::FailedPrecondition(
            "adding a prefix requires exactly one existing opposite-family prefix".to_string(),
        )
        .into());
    }
    if !db::network_prefix::containing_prefix(&mut txn, &prefix.prefix.to_string())
        .await?
        .is_empty()
    {
        return Err(CarbideError::InvalidArgument(
            "prefix overlaps with an existing one".to_string(),
        )
        .into());
    }
    reject_vpc_prefix_overlaps(txn.as_mut(), &[prefix.prefix], None).await?;
    // An unattached Underlay has no tenant VPC. Any overlapping grant rejects
    // the append, so a successful addition has no grant to bind.
    db::provider_ip_block::grant_for_prefix(&mut txn, None, prefix.prefix, &[])
        .await
        .map_err(CarbideError::from)?;
    let segment = db::network_segment::add_prefix(&segment, &prefix, txn.as_mut())
        .await
        .map_err(|error| {
            // Keep backstop constraints diagnostic even for writers outside the
            // overlap guard. The normal range/family probes reject first.
            let constraint = match &error {
                DatabaseError::Sqlx(error) => error
                    .source
                    .as_database_error()
                    .and_then(|error| error.constraint()),
                _ => None,
            };
            if db::network_prefix::is_overlap_constraint(constraint) {
                CarbideError::InvalidArgument("prefix overlaps with an existing one".to_string())
            } else if db::network_prefix::is_family_constraint(constraint) {
                CarbideError::FailedPrecondition(
                    "network segment already has a prefix for this family".to_string(),
                )
            } else if db::network_prefix::is_dhcpv6_link_address_constraint(constraint) {
                CarbideError::InvalidArgument(
                    "DHCPv6 link-address conflicts with an existing prefix".to_string(),
                )
            } else {
                CarbideError::from(error)
            }
        })?;
    db::dns::ensure_reverse_zones(&[prefix.prefix], &mut txn).await?;
    txn.commit().await?;
    Ok(Response::new(segment.into()))
}

pub(crate) async fn attach_to_vpc(
    api: &Api,
    request: Request<rpc::AttachNetworkSegmentToVpcRequest>,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    crate::api::log_request_data(&request);

    let rpc::AttachNetworkSegmentToVpcRequest {
        network_segment_id,
        vpc_id,
        allow_replace,
        ..
    } = request.into_inner();

    let segment_id =
        network_segment_id.ok_or(CarbideError::MissingArgument("network_segment_id"))?;
    let vpc_id = vpc_id.ok_or(CarbideError::MissingArgument("vpc_id"))?;

    let mut txn = api.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;

    let vpcs = db::vpc::find_by_with_lock(
        txn.as_mut(),
        ObjectColumnFilter::One(db::vpc::IdColumn, &vpc_id),
        db::vpc::VpcRowLock::Mutation,
    )
    .await?;
    let vpc = vpcs.first().ok_or_else(|| CarbideError::NotFoundError {
        kind: "vpc",
        id: vpc_id.to_string(),
    })?;

    let segment = db::network_segment::find_by(
        &mut txn,
        ObjectColumnFilter::One(network_segment::IdColumn, &segment_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?
    .into_iter()
    .find(|segment| !segment.is_marked_as_deleted())
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "network segment",
        id: segment_id.to_string(),
    })?;

    if segment.config.segment_type != NetworkSegmentType::HostInband {
        return Err(CarbideError::InvalidArgument(format!(
            "only host_inband network segments can be attached to a VPC with this API, got {}",
            segment.config.segment_type
        ))
        .into());
    }

    vpc.config
        .network_virtualization_type
        .ensure_supports_segment(&segment)
        .map_err(CarbideError::from)?;

    let network_segment = match segment.config.vpc_id {
        Some(current_vpc_id) if current_vpc_id == vpc_id => segment,
        Some(current_vpc_id) if !allow_replace => {
            return Err(CarbideError::FailedPrecondition(format!(
                "network segment {} is already attached to VPC {}",
                segment.id, current_vpc_id
            ))
            .into());
        }
        _ => {
            let prefixes = segment
                .prefixes
                .iter()
                .filter(|prefix| prefix.vpc_prefix_id.is_none())
                .map(|prefix| prefix.prefix)
                .collect::<Vec<_>>();
            reject_vpc_prefix_overlaps(&mut txn, &prefixes, Some(vpc_id)).await?;
            db::network_segment::attach_to_vpc(&segment, txn.as_mut(), vpc_id).await?
        }
    };

    txn.commit().await?;
    Ok(Response::new(network_segment.into()))
}

pub(crate) async fn delete(
    api: &Api,
    request: Request<rpc::NetworkSegmentDeletionRequest>,
) -> Result<Response<rpc::NetworkSegmentDeletionResult>, Status> {
    crate::api::log_request_data(&request);

    let rpc::NetworkSegmentDeletionRequest { id, .. } = request.into_inner();
    let segment_id = id.ok_or(CarbideError::MissingArgument("id"))?;
    let mut txn = api.txn_begin().await?;
    // Read the prefix list after any append commits, so deletion removes every
    // reverse zone rather than acting on a pre-append snapshot. Reuse the
    // existing overlap lock/order; deletes also wait for its site-wide readers.
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;

    let mut segments = db::network_segment::find_by(
        &mut txn,
        ObjectColumnFilter::One(network_segment::IdColumn, &segment_id),
        NetworkSegmentSearchConfig::default(),
    )
    .await?;

    let segment = match segments.len() {
        1 => segments.remove(0),
        _ => {
            return Err(CarbideError::NotFoundError {
                kind: "network segment",
                id: segment_id.to_string(),
            }
            .into());
        }
    };

    db::network_segment::mark_as_deleted(&segment, &mut txn).await?;

    // Release the reverse zones created by ensure_reverse_zones when this
    // segment was saved. Other segments can still share a zone.
    let prefixes = segment
        .prefixes
        .iter()
        .map(|network_prefix| network_prefix.prefix)
        .collect::<Vec<_>>();
    db::dns::remove_reverse_zones(&prefixes, segment.id, &mut txn).await?;

    txn.commit().await?;

    Ok(Response::new(rpc::NetworkSegmentDeletionResult {}))
}

pub(crate) async fn for_vpc(
    api: &Api,
    request: Request<rpc::VpcSearchQuery>,
) -> Result<Response<rpc::NetworkSegmentList>, Status> {
    crate::api::log_request_data(&request);

    let rpc::VpcSearchQuery { id, .. } = request.into_inner();

    let uuid = id.ok_or_else(|| CarbideError::InvalidArgument("id".to_string()))?;

    let results = db::network_segment::for_vpc(&api.database_connection, uuid).await?;

    Ok(Response::new(rpc::NetworkSegmentList {
        network_segments: results.into_iter().map(Into::into).collect(),
    }))
}

pub(crate) async fn find_state_histories(
    api: &Api,
    request: Request<rpc::NetworkSegmentStateHistoriesRequest>,
) -> Result<Response<rpc::StateHistories>, Status> {
    log_request_data(&request);
    let segment_ids = request.into_inner().network_segment_ids;

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if segment_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if segment_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let results = db::state_history::find_by_object_ids(
        api.pg_pool(),
        db::state_history::StateHistoryTableId::NetworkSegment,
        &segment_ids,
    )
    .await?;

    let mut response = rpc::StateHistories::default();
    for (segment_id, records) in results {
        response.histories.insert(
            segment_id,
            rpc::StateHistoryRecords {
                records: records.into_iter().map(Into::into).collect(),
            },
        );
    }

    Ok(tonic::Response::new(response))
}

/// Validate and save a startup segment as Ready. The caller holds the overlap lock
/// and creates the reverse zones for everything saved in its transaction.
pub(crate) async fn save_initial_segment(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    ns: NewNetworkSegment,
    allocate_svi_ip: bool,
    allocations: &SegmentAllocations<'_>,
) -> Result<NetworkSegment, CarbideError> {
    let grants = validate_segment_persistence(txn, &ns).await?;
    save_validated_segment(
        api,
        txn,
        ns,
        true,
        SegmentAdmission {
            allocate_svi_ip,
            grants,
        },
        allocations,
    )
    .await
}

/// Persist a validated segment and its allocations in the same transaction.
/// The caller updates reverse DNS before committing.
async fn save_validated_segment(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    mut ns: NewNetworkSegment,
    set_to_ready: bool,
    admission: SegmentAdmission,
    allocations: &SegmentAllocations<'_>,
) -> Result<NetworkSegment, CarbideError> {
    match (ns.segment_type, &allocations.overlay) {
        (NetworkSegmentType::Underlay, None) => {}
        (
            _,
            Some(OverlayAllocations {
                network_segment_id,
                prepared,
            }),
        ) if ns.segment_type != NetworkSegmentType::Underlay && *network_segment_id == ns.id => {
            ns.vlan_id = Some(
                allocate_segment_value(
                    api,
                    &ns,
                    &api.common_pools.ethernet.pool_vlan_id,
                    VLAN_ALLOCATION_SLOT,
                    txn,
                    prepared.as_ref().map(|pair| &pair.vlan),
                )
                .await?,
            );
            ns.vni = Some(
                allocate_segment_value(
                    api,
                    &ns,
                    &api.common_pools.ethernet.pool_vni,
                    VNI_ALLOCATION_SLOT,
                    txn,
                    prepared.as_ref().map(|pair| &pair.vni),
                )
                .await?,
            );
        }
        _ => {
            return Err(CarbideError::internal(
                "network segment allocations do not match the segment being saved".to_owned(),
            ));
        }
    }
    let initial_state = if set_to_ready {
        NetworkSegmentControllerState::Ready
    } else {
        NetworkSegmentControllerState::Provisioning
    };
    let mut network_segment = match db::network_segment::persist(ns, txn, initial_state).await {
        Ok(segment) => segment,
        Err(DatabaseError::Sqlx(error))
            if db::network_prefix::is_overlap_constraint(
                error
                    .source
                    .as_database_error()
                    .and_then(|error| error.constraint()),
            ) =>
        {
            return Err(CarbideError::InvalidArgument(
                "prefix overlaps with an existing one".to_string(),
            ));
        }
        Err(err) => {
            return Err(err.into());
        }
    };

    for prefix in &network_segment.prefixes {
        if let Some(grant) = admission.grants.get(&prefix.prefix) {
            db::provider_ip_block::bind_segment_prefix(txn, prefix.id, *grant).await?;
        }
    }
    if admission.allocate_svi_ip {
        db::network_segment::allocate_svi_ip(&network_segment, txn).await?;
        let network_segments = db::network_segment::find_by(
            txn.as_mut(),
            ObjectColumnFilter::One(network_segment::IdColumn, &network_segment.id),
            NetworkSegmentSearchConfig::default(),
        )
        .await?;

        network_segment = network_segments
            .first()
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "NetworkSegment",
                id: network_segment.id.to_string(),
            })?
            .clone();
    }

    Ok(network_segment)
}

/// Checks persisted prefixes and the forward domain under the overlap lock.
/// Remote RPC creation runs this before provider work and repeats it at save.
pub(crate) async fn validate_segment_persistence(
    txn: &mut db::Transaction<'_>,
    ns: &NewNetworkSegment,
) -> CarbideResult<HashMap<IpNetwork, uuid::Uuid>> {
    if let Some(domain_id) = ns.subdomain_id {
        db::dns::domain::lock_live_for_reference(txn.as_mut(), domain_id).await?;
    }

    let mut prefixes = Vec::with_capacity(ns.prefixes.len());
    for prefix in &ns.prefixes {
        if let Some(gateway) = prefix.gateway {
            validate_gateway(prefix.prefix, gateway)?;
        }
        prefixes.push(prefix.prefix);
        if !db::network_prefix::containing_prefix(txn.as_mut(), &prefix.prefix.to_string())
            .await?
            .is_empty()
        {
            return Err(CarbideError::InvalidArgument(
                "prefix overlaps with an existing one".to_string(),
            ));
        }
    }
    // Configured networks also need these checks: scoped prefixes must not
    // overlap direct prefixes. Bootstrap still permits global VPC parents;
    // the RPC's attached-segment rule above is intentionally stricter.
    reject_vpc_prefix_overlaps(txn.as_mut(), &prefixes, None).await?;

    let mut grants = HashMap::new();
    let vpc = (ns.segment_type == NetworkSegmentType::Tenant)
        .then_some(ns.vpc_id)
        .flatten();
    for prefix in &ns.prefixes {
        if let Some((grant, _)) =
            db::provider_ip_block::grant_for_prefix(txn, vpc, prefix.prefix, &[]).await?
        {
            grants.insert(prefix.prefix, grant);
        }
    }
    Ok(grants)
}

/// Holds the VLAN and VNI reservations used to save a segment. Dropping a pair
/// leaves its saved requests for recovery after their attachment deadlines.
/// Underlay does not request values from either pool.
pub(crate) struct SegmentAllocations<'a> {
    overlay: Option<OverlayAllocations<'a>>,
}

struct OverlayAllocations<'a> {
    network_segment_id: NetworkSegmentId,
    prepared: Option<PreparedOverlayAllocations<'a>>,
}

struct PreparedOverlayAllocations<'a> {
    vlan: Allocation<'a, i16>,
    vni: Allocation<'a, i32>,
    completion_deadline: Instant,
}

// Final attachment and configured startup SQL phases use the same five-second cap.
pub(crate) const SEGMENT_COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);
// Both registry reads and provider preparations share the attachment window,
// leaving SEGMENT_COMPLETION_TIMEOUT for the final transaction.
const SEGMENT_PREPARATION_TIMEOUT: Duration =
    FOREGROUND_ATTACHMENT_TIMEOUT.saturating_sub(SEGMENT_COMPLETION_TIMEOUT);
const SEGMENT_PREPARATION_OPERATION: &str = "network segment allocation preparation";

/// Retains the exhausted pool for the RPC diagnostic and startup cleanup check.
#[derive(Debug)]
pub(crate) struct SegmentPreparationError<'a> {
    pub(crate) error: CarbideError,
    pub(crate) exhausted_pool: Option<&'a str>,
}

impl SegmentPreparationError<'_> {
    /// A competing create can commit after admission. Check its segment ID before
    /// reporting a slot conflict. A pending reservation alone keeps its original status.
    async fn into_create_status(
        self,
        api: &Api,
        requested_id: Option<NetworkSegmentId>,
        explicit_segment: Option<&NewNetworkSegment>,
    ) -> Status {
        if let Some(id) = requested_id
            && self.error.is_pool_owner_slot_conflict()
        {
            let lookup =
                async {
                    let mut txn = database_transaction(&api.database_connection).await?;
                    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
                    match ensure_requested_id_available(&mut txn, Some(id)).await {
                        Err(duplicate @ CarbideError::AlreadyFoundError { .. }) => {
                            let Some(ns) = explicit_segment else {
                                return Ok(Some(duplicate));
                            };
                            // Check the committed winner in the same order as admission.
                            // A pending reservation has no segment or prefix to compare.
                            let conflict =
                                match validate_creation(api, &mut txn, ns, VpcRowLock::Mutation)
                                    .await
                                {
                                    Ok(_) => duplicate,
                                    Err(error @ CarbideError::DBError(_)) => return Err(error),
                                    Err(admission_error) => admission_error,
                                };
                            return Ok(Some(conflict));
                        }
                        result => result?,
                    }
                    txn.commit().await?;
                    Ok(None)
                };
            let deadline = Instant::now() + SEGMENT_COMPLETION_TIMEOUT;
            match segment_sql_until(api, deadline, "network segment ID lookup", lookup).await {
                Ok(Some(error)) | Err(error @ CarbideError::ResourcePoolCancelled { .. }) => {
                    return error.into();
                }
                Err(error) => {
                    tracing::warn!(%id, %error, "Could not confirm a duplicate network segment ID after an allocation conflict")
                }
                Ok(None) => {}
            }
        }
        let mut status = Status::from(self.error);
        if let Some(pool) = self.exhausted_pool {
            let text = status
                .metadata()
                .get("nico-error-text")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_else(|| status.message());
            let text = format!("resource pool `{pool}`: {text}");
            crate::errors::insert_ascii_metadata(&mut status, "nico-error-text", &text);
        }
        status
    }
}

impl From<CarbideError> for SegmentPreparationError<'_> {
    fn from(error: CarbideError) -> Self {
        Self {
            error,
            exhausted_pool: None,
        }
    }
}

impl From<SegmentPreparationError<'_>> for CarbideError {
    fn from(failure: SegmentPreparationError<'_>) -> Self {
        failure.error
    }
}

impl<'a> SegmentAllocations<'a> {
    /// An overlay needs preparation if either its VLAN or its VNI is reserved
    /// outside the segment transaction. An uncached pool can resolve only to Integrated.
    pub(crate) fn requires_external_preparation(
        api: &Api,
        segment_type: NetworkSegmentType,
    ) -> bool {
        segment_type != NetworkSegmentType::Underlay
            && [
                api.common_pools.ethernet.pool_vlan_id.name(),
                api.common_pools.ethernet.pool_vni.name(),
            ]
            .into_iter()
            .any(|name| {
                api.resource_pool_registry
                    .get(name)
                    .is_some_and(|pool| pool.backend.requires_external_preparation())
            })
    }

    /// Prepare the overlay reservations after external admission releases its transaction.
    pub(crate) async fn prepare_external(
        api: &'a Api,
        ns: &NewNetworkSegment,
    ) -> Result<Self, SegmentPreparationError<'a>> {
        Self::prepare_with_timeout(api, ns, SEGMENT_PREPARATION_TIMEOUT).await
    }

    /// Shorten the pair budget in tests while using the normal provider transport and cleanup.
    #[cfg(test)]
    pub(crate) async fn prepare_with_test_timeout(
        api: &'a Api,
        ns: &NewNetworkSegment,
        timeout: Duration,
    ) -> Result<Self, SegmentPreparationError<'a>> {
        Self::prepare_with_timeout(api, ns, timeout).await
    }

    async fn prepare_with_timeout(
        api: &'a Api,
        ns: &NewNetworkSegment,
        timeout: Duration,
    ) -> Result<Self, SegmentPreparationError<'a>> {
        let deadline = Instant::now() + timeout;
        let cancel = api.cancel_token.child_token();
        let preparation =
            Self::prepare_pair(api, ns, &cancel, deadline + SEGMENT_COMPLETION_TIMEOUT);
        tokio::pin!(preparation);
        let interruption = tokio::select! {
            biased;
            _ = api.cancel_token.cancelled() => ResourcePoolBackendError::Cancelled {
                operation: SEGMENT_PREPARATION_OPERATION,
            },
            _ = tokio::time::sleep_until(deadline) => ResourcePoolBackendError::DeadlineExceeded {
                operation: SEGMENT_PREPARATION_OPERATION,
            },
            result = &mut preparation => return result,
        };
        cancel.cancel();
        // Let both slots record cancellation within one final SQL window. If SQL
        // stays blocked, recovery expires the saved foreground requests by ID.
        let cleanup = async {
            match preparation.await {
                Ok(unused) => unused.cancel(api).await,
                Err(failure) if failure.exhausted_pool.is_some() => return Some(failure),
                Err(_) => {}
            }
            None
        };
        let cleanup_deadline = deadline.min(Instant::now()) + SEGMENT_COMPLETION_TIMEOUT;
        match tokio::time::timeout_at(cleanup_deadline, cleanup).await {
            // Startup can wait for the specific pool if preparation observed a
            // shortage just before its cleanup ran into the deadline.
            Ok(Some(shortage)) if !api.cancel_token.is_cancelled() => return Err(shortage),
            Err(_) => {
                tracing::warn!(network_segment_id = %ns.id, "Cleanup timed out for network segment reservations")
            }
            _ => {}
        }
        Err(CarbideError::from(interruption).into())
    }

    async fn prepare_pair(
        api: &'a Api,
        ns: &NewNetworkSegment,
        cancel: &CancellationToken,
        completion_deadline: Instant,
    ) -> Result<Self, SegmentPreparationError<'a>> {
        let vlan = prepare_segment_allocation(
            api,
            ns,
            &api.common_pools.ethernet.pool_vlan_id,
            VLAN_ALLOCATION_SLOT,
            cancel,
        )
        .await
        .map_err(|error| SegmentPreparationError {
            exhausted_pool: error
                .is_pool_exhausted()
                .then_some(api.common_pools.ethernet.pool_vlan_id.name()),
            error,
        })?;
        // Check a provider VLAN before requesting a VNI. Integrated assigns its
        // value later, in the transaction that saves the segment.
        let vlan_validation = vlan
            .value()
            .map(|value| validate_vlan_assignment(*value, vlan.route_target_policy()))
            .transpose();
        if let Err(error) = vlan_validation {
            if let Err(cleanup_error) = vlan.cancel(&api.database_connection).await {
                tracing::error!(
                    network_segment_id = %ns.id, slot = VLAN_ALLOCATION_SLOT,
                    error = %cleanup_error, "could not cancel invalid segment VLAN allocation",
                );
            }
            return Err(error.into());
        }
        let vni = match prepare_segment_allocation(
            api,
            ns,
            &api.common_pools.ethernet.pool_vni,
            VNI_ALLOCATION_SLOT,
            cancel,
        )
        .await
        {
            Ok(vni) => vni,
            Err(error) => {
                // Keep the VNI error even if the VLAN stays locked through the
                // last cleanup window. Recovery can cancel that original VLAN by ID.
                match tokio::time::timeout_at(
                    completion_deadline,
                    vlan.cancel(&api.database_connection),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(cleanup_error)) => tracing::error!(
                        network_segment_id = %ns.id, error = %cleanup_error,
                        "Could not cancel segment VLAN after VNI preparation failed",
                    ),
                    Err(_) => tracing::warn!(
                        network_segment_id = %ns.id,
                        "Cleanup timed out for segment VLAN after VNI preparation failed",
                    ),
                }
                return Err(SegmentPreparationError {
                    exhausted_pool: error
                        .is_pool_exhausted()
                        .then_some(api.common_pools.ethernet.pool_vni.name()),
                    error,
                });
            }
        };
        let validation = vni
            .value()
            .map(|value| super::vni::validate(*value, vni.route_target_policy()))
            .transpose();
        let allocations = Self {
            overlay: Some(OverlayAllocations {
                network_segment_id: ns.id,
                prepared: Some(PreparedOverlayAllocations {
                    vlan,
                    vni,
                    completion_deadline,
                }),
            }),
        };
        if let Err(error) = validation {
            allocations.cancel(api).await;
            return Err(error.into());
        }
        Ok(allocations)
    }

    pub(crate) fn underlay() -> Self {
        Self { overlay: None }
    }

    /// Select and allocate each slot only when saving in the entity transaction.
    /// Admission and VLAN failures precede any VNI lookup on this path.
    pub(crate) fn entity_transaction(ns: &NewNetworkSegment) -> Self {
        Self {
            overlay: (ns.segment_type != NetworkSegmentType::Underlay).then_some(
                OverlayAllocations {
                    network_segment_id: ns.id,
                    prepared: None,
                },
            ),
        }
    }

    /// Shares the final SQL policy between API and configured creation. The
    /// conservative deadline starts before the first registry lookup, so final
    /// attachment cannot use time already spent preparing either value. If the
    /// deadline passes after COMMIT is sent, callers that supplied an ID can
    /// look it up. A generated ID may be unavailable after a lost response.
    /// A committed attachment protects its allocation from cancellation.
    pub(crate) async fn complete<T>(
        &self,
        api: &Api,
        completion: impl Future<Output = CarbideResult<T>>,
    ) -> CarbideResult<T> {
        let transaction_deadline = Instant::now() + SEGMENT_COMPLETION_TIMEOUT;
        let deadline = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.prepared.as_ref())
            .map(|prepared| prepared.completion_deadline)
            .map_or(transaction_deadline, |deadline| {
                deadline.min(transaction_deadline)
            });
        segment_sql_until(
            api,
            deadline,
            "network segment creation completion",
            completion,
        )
        .await
    }

    /// Best-effort cancellation preserves each cleanup failure's segment and slot.
    /// The saved foreground deadlines let recovery finish if this caller is dropped.
    pub(crate) async fn cancel(&self, api: &Api) {
        if let Some(OverlayAllocations {
            network_segment_id,
            prepared: Some(PreparedOverlayAllocations { vlan, vni, .. }),
        }) = &self.overlay
        {
            let log_failure = |slot, result| {
                if let Err(error) = result {
                    tracing::error!(%network_segment_id, slot, %error, "could not save cancellation of segment allocation");
                }
            };
            let (vlan, vni) = tokio::join!(
                vlan.cancel(&api.database_connection),
                vni.cancel(&api.database_connection),
            );
            log_failure(VLAN_ALLOCATION_SLOT, vlan);
            log_failure(VNI_ALLOCATION_SLOT, vni);
        }
    }
}

fn validate_vlan_assignment(
    value: i16,
    route_target_policy: Option<&model::resource_pool::remote::ProviderRouteTargetPolicy>,
) -> CarbideResult<()> {
    super::vni::reject_route_target_policy(route_target_policy)?;
    if !(1..=4094).contains(&value) {
        return Err(CarbideError::internal(format!(
            "VLAN provider returned `{value}`; expected a value between 1 and 4094"
        )));
    }
    Ok(())
}

async fn prepare_segment_allocation<'a, T>(
    api: &'a Api,
    ns: &NewNetworkSegment,
    pool: &'a ResourcePool<T>,
    slot: &'static str,
    cancel: &CancellationToken,
) -> CarbideResult<Allocation<'a, T>>
where
    T: ToString + FromStr + Send + Sync + 'static,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let selected = cancel
        .run_until_cancelled(async {
            if api.resource_pool_registry.get(pool.name()).is_some() {
                return api
                    .resource_pool_registry
                    .select_for_allocation(&mut api.db_reader(), pool)
                    .await;
            }
            // Bound an uncached registry lookup on the server as well. Dropping
            // the client wait alone can leave the connection busy in PostgreSQL.
            let mut txn = database_transaction(&api.database_connection).await?;
            let selected = api
                .resource_pool_registry
                .select_for_allocation(&mut txn, pool)
                .await?;
            txn.commit().await?;
            Ok(selected)
        })
        .await
        .ok_or_else(|| {
            CarbideError::from(ResourcePoolBackendError::Cancelled {
                operation: SEGMENT_PREPARATION_OPERATION,
            })
        })?
        .map_err(|error| allocation_error(api, pool.value_type, &ns.name, slot, error))?;
    selected
        .prepare_allocation(
            &api.database_connection,
            OwnerType::NetworkSegment,
            &ns.id.to_string(),
            slot,
            None,
            cancel,
        )
        .await
        .map(|allocation| allocation.with_integrated_owner(&ns.name))
        .map_err(|error| allocation_error(api, pool.value_type, &ns.name, slot, error))
}

async fn allocate_segment_value<'a, T>(
    api: &'a Api,
    ns: &NewNetworkSegment,
    pool: &'a ResourcePool<T>,
    slot: &'static str,
    txn: &mut db::Transaction<'_>,
    prepared: Option<&Allocation<'a, T>>,
) -> CarbideResult<T>
where
    T: ToString + FromStr + Clone + Send + Sync + 'static,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let result = match prepared {
        Some(allocation) => allocation.allocate(txn).await,
        None => {
            let selected = api
                .resource_pool_registry
                .select_for_allocation(&mut *txn, pool)
                .await
                .map_err(|error| allocation_error(api, pool.value_type, &ns.name, slot, error))?;
            selected
                .allocate_in_transaction(txn, OwnerType::NetworkSegment, &ns.name, None)
                .await
        }
    };
    result.map_err(|error| allocation_error(api, pool.value_type, &ns.name, slot, error))
}

fn allocation_error(
    api: &Api,
    value_type: ValueType,
    integrated_owner: &str,
    slot: &str,
    error: ResourcePoolBackendError,
) -> CarbideError {
    // Preserve Integrated lifecycle metrics and pool-specific public text.
    // Remote errors use the shared provider error mapping.
    let error = match error {
        ResourcePoolBackendError::Integrated(error) => error,
        ResourcePoolBackendError::Registry(ResourcePoolRegistryError::Database(error)) => {
            error.into()
        }
        error => return error.into(),
    };
    db::resource_pool::emit_allocation_failure(
        &api.instrumentation,
        value_type,
        integrated_owner,
        false,
        slot,
        &error,
    );
    if matches!(
        &error,
        ResourcePoolDatabaseError::ResourcePool(model::resource_pool::ResourcePoolError::Empty)
    ) {
        return CarbideError::ResourceExhausted(format!("pool {slot}"));
    }
    error.into()
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::{FailsWith, Yields};
    use carbide_test_support::{Case, check_cases};
    use model::resource_pool::remote::{ProviderRouteTargetMode, ProviderRouteTargetPolicy};

    use super::*;

    #[test]
    fn validates_provider_vlan_assignments() {
        check_cases(
            [
                Case {
                    scenario: "first usable VLAN",
                    input: (1, None),
                    expect: Yields(()),
                },
                Case {
                    scenario: "last usable VLAN",
                    input: (4094, None),
                    expect: Yields(()),
                },
                Case {
                    scenario: "priority tag is not a VLAN",
                    input: (0, None),
                    expect: FailsWith(tonic::Code::Internal),
                },
                Case {
                    scenario: "reserved tag is not a VLAN",
                    input: (4095, None),
                    expect: FailsWith(tonic::Code::Internal),
                },
                Case {
                    scenario: "segment VLANs cannot apply provider route targets",
                    input: (
                        42,
                        Some(ProviderRouteTargetPolicy {
                            mode: ProviderRouteTargetMode::Preserve,
                            imports: None,
                            exports: None,
                            peer_identity: Vec::new(),
                        }),
                    ),
                    expect: FailsWith(tonic::Code::FailedPrecondition),
                },
            ],
            |(value, policy)| {
                validate_vlan_assignment(value, policy.as_ref())
                    .map_err(|error| tonic::Status::from(error).code())
            },
        );
    }

    /// Invalid caller data must fail before a database transaction. Each row
    /// protects a different syntax or cross-field validation boundary.
    #[test]
    fn rejects_invalid_added_prefix_settings() {
        let cases = [
            // A malformed CIDR is not a storage or lifecycle failure.
            (
                "malformed network",
                "not-a-cidr/64",
                None,
                0,
                None,
                "invalid prefix CIDR: not-a-cidr/64",
            ),
            // ipnetwork otherwise treats a bare address as a /128 host network.
            (
                "explicit CIDR length",
                "2001:db8::",
                None,
                0,
                None,
                "prefix CIDR requires an explicit numeric prefix length",
            ),
            // PostgreSQL CIDR rejects host bits; diagnose them at the RPC boundary.
            (
                "IPv6 host bits",
                "2001:db8::1/64",
                None,
                0,
                None,
                "prefix must not have host bits set",
            ),
            // A negative stored count makes allocation fail internally; reject it here.
            (
                "negative reservation",
                "2001:db8::/64",
                None,
                -1,
                None,
                "reserve_first must be non-negative",
            ),
            // IPv4 routing metadata cannot be omitted.
            (
                "missing IPv4 gateway",
                "192.0.2.0/24",
                None,
                0,
                None,
                "an IPv4 prefix requires an IPv4 gateway within the prefix",
            ),
            // A syntactically invalid gateway must not become an INTERNAL error.
            (
                "malformed gateway",
                "192.0.2.0/24",
                Some("invalid"),
                0,
                None,
                "invalid gateway address",
            ),
            // Address family and containment are independent of CIDR syntax.
            (
                "wrong-family gateway",
                "192.0.2.0/24",
                Some("2001:db8::1"),
                0,
                None,
                "an IPv4 prefix requires an IPv4 gateway within the prefix",
            ),
            // A same-family gateway must also be in the supplied network.
            (
                "out-of-prefix gateway",
                "192.0.2.0/24",
                Some("192.0.3.1"),
                0,
                None,
                "an IPv4 prefix requires an IPv4 gateway within the prefix",
            ),
            // Ordinary IPv4 network endpoints cannot be advertised as routers.
            (
                "network address gateway",
                "192.0.2.0/24",
                Some("192.0.2.0"),
                0,
                None,
                "an IPv4 gateway must not be the network or broadcast address",
            ),
            // Containment alone also admits the directed broadcast address.
            (
                "broadcast address gateway",
                "192.0.2.0/24",
                Some("192.0.2.255"),
                0,
                None,
                "an IPv4 gateway must not be the network or broadcast address",
            ),
            // IPv6 uses relay selection, not the IPv4 gateway field.
            (
                "gateway on IPv6",
                "2001:db8::/64",
                Some("2001:db8::1"),
                0,
                None,
                "gateway is not accepted for an IPv6 prefix",
            ),
            // Relay selectors must be IPv6, rather than silently ignored input.
            (
                "wrong-family relay",
                "2001:db8::/64",
                None,
                0,
                Some("192.0.2.1"),
                "dhcpv6_link_address must be an IPv6 address",
            ),
            // Relay metadata is stored only on the appended IPv6 prefix.
            (
                "relay on IPv4",
                "192.0.2.0/24",
                Some("192.0.2.1"),
                0,
                Some("2001:db8::1"),
                "dhcpv6_link_address requires an IPv6 prefix",
            ),
        ]
        .map(
            |(scenario, prefix, gateway, reserve_first, relay, diagnostic)| {
                carbide_test_support::Case {
                    scenario,
                    input: rpc::AddNetworkSegmentPrefixRequest {
                        prefix: prefix.to_string(),
                        gateway: gateway.map(str::to_string),
                        reserve_first,
                        dhcpv6_link_address: relay.map(str::to_string),
                        ..Default::default()
                    },
                    expect: carbide_test_support::Outcome::FailsWith((
                        tonic::Code::InvalidArgument,
                        diagnostic.to_string(),
                    )),
                }
            },
        );
        carbide_test_support::check_cases(cases, |request| {
            parse_added_prefix(&request).map(|_| ()).map_err(|error| {
                let error: Status = error.into();
                (error.code(), error.message().to_string())
            })
        });
    }

    /// A /31 uses both endpoint addresses on a point-to-point link, so the
    /// ordinary network/broadcast guard must not reject either gateway.
    #[test]
    fn accepts_point_to_point_gateway_endpoints() {
        let cases = [
            // The low endpoint is usable despite equaling the network address.
            ("low /31 endpoint", "192.0.2.0"),
            // The high endpoint is usable despite equaling broadcast().
            ("high /31 endpoint", "192.0.2.1"),
        ]
        .map(|(scenario, gateway)| carbide_test_support::Case {
            scenario,
            input: gateway,
            expect: carbide_test_support::Outcome::Yields(()),
        });
        carbide_test_support::check_cases(cases, |gateway| {
            parse_added_prefix(&rpc::AddNetworkSegmentPrefixRequest {
                prefix: "192.0.2.0/31".to_string(),
                gateway: Some(gateway.to_string()),
                ..Default::default()
            })
            .map(|_| ())
            .map_err(|error| error.to_string())
        });
    }
}
