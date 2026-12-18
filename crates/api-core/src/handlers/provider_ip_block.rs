// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use ::rpc::{common, forge as rpc};
use db::provider_ip_block as blocks;
use ipnetwork::IpNetwork;
use itertools::Itertools;
use model::provider_ip_block::{
    AllocationRequest, GrantRequest, PrefixSelection, ProviderIpBlock, ProviderIpConstraintType,
    ProviderIpRoutingType, SourceRegistration,
};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::api::{Api, log_request_data};
use crate::{CarbideError, CarbideResult};

pub(super) fn allocation_fabric(api: &Api) -> blocks::AllocationFabric<'_> {
    blocks::AllocationFabric {
        configured: api
            .eth_data
            .site_fabric_prefixes
            .as_ref()
            .map_or(&[], |ranges| ranges.as_slice()),
        require_operator_root: !api.runtime_config.site_fabric_prefixes.is_empty(),
    }
}

fn required_uuid(value: Option<common::Uuid>, field: &'static str) -> CarbideResult<Uuid> {
    let id = Uuid::try_from(value.ok_or(CarbideError::MissingArgument(field))?)
        .map_err(|_| CarbideError::InvalidArgument(format!("{field} must be a UUID")))?;
    if id.is_nil() {
        return Err(CarbideError::InvalidArgument(format!(
            "{field} must be a nonzero UUID"
        )));
    }
    Ok(id)
}

fn proto_id(id: Uuid) -> common::Uuid {
    common::Uuid {
        value: id.to_string(),
    }
}

fn cidr(value: &str) -> CarbideResult<IpNetwork> {
    let p: IpNetwork = value
        .parse()
        .map_err(|_| CarbideError::InvalidArgument(format!("invalid CIDR: {value}")))?;
    if !value.contains('/')
        || p.ip() != p.network()
        || matches!(p.ip(),std::net::IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some())
    {
        return Err(CarbideError::InvalidArgument(format!(
            "expected canonical CIDR: {value}"
        )));
    }
    Ok(p)
}

fn length(n: u32) -> CarbideResult<u8> {
    u8::try_from(n)
        .ok()
        .filter(|n| *n <= 128)
        .ok_or_else(|| CarbideError::InvalidArgument(format!("invalid prefix length {n}")))
}

fn selection(request: Option<rpc::ProviderPrefixSelection>) -> CarbideResult<PrefixSelection> {
    use rpc::provider_prefix_selection::Value;
    match request
        .and_then(|s| s.value)
        .ok_or(CarbideError::MissingArgument("prefix selection"))?
    {
        Value::PrefixLength(n) => Ok(PrefixSelection::Length(length(n)?)),
        Value::ExactPrefix(p) => Ok(PrefixSelection::Exact(cidr(&p)?)),
    }
}

fn to_rpc(b: ProviderIpBlock) -> rpc::ProviderIpBlock {
    let routing = match b.routing_type {
        ProviderIpRoutingType::DatacenterOnly => rpc::ProviderIpRoutingType::DatacenterOnly,
        ProviderIpRoutingType::Public => rpc::ProviderIpRoutingType::Public,
    };
    rpc::ProviderIpBlock {
        id: Some(proto_id(b.id)),
        prefix: b.prefix.to_string(),
        routing_type: routing.into(),
        site_prefix_id: b.site_prefix_id,
        parent_id: b.parent_id.map(proto_id),
        tenant_organization_id: b.tenant_organization_id,
        allocation_id: b.allocation_id.map(proto_id),
        constraint_id: b.allocation_constraint_id.map(proto_id),
        constraint_type: match b.constraint_type {
            None => rpc::ProviderIpConstraintType::Unspecified,
            Some(ProviderIpConstraintType::Reserved) => rpc::ProviderIpConstraintType::Reserved,
            Some(ProviderIpConstraintType::OnDemand) => rpc::ProviderIpConstraintType::OnDemand,
            Some(ProviderIpConstraintType::Preemptible) => {
                rpc::ProviderIpConstraintType::Preemptible
            }
        }
        .into(),
    }
}

fn list(rows: Vec<ProviderIpBlock>) -> rpc::ProviderIpBlockList {
    rpc::ProviderIpBlockList {
        blocks: rows.into_iter().map(to_rpc).collect(),
    }
}

fn parse_source(r: rpc::RegisterProviderIpSourceRequest) -> CarbideResult<SourceRegistration> {
    let id = required_uuid(r.id, "source ID")?;
    let prefix = cidr(&r.prefix)?;
    let routing = match rpc::ProviderIpRoutingType::try_from(r.routing_type) {
        Ok(rpc::ProviderIpRoutingType::DatacenterOnly) => ProviderIpRoutingType::DatacenterOnly,
        Ok(rpc::ProviderIpRoutingType::Public) => ProviderIpRoutingType::Public,
        _ => {
            return Err(CarbideError::InvalidArgument(
                "provider IP routing type is required".into(),
            ));
        }
    };
    Ok(SourceRegistration {
        id,
        prefix,
        routing_type: routing,
        site_prefix_id: r.site_prefix_id,
    })
}

pub(crate) async fn register_source(
    api: &Api,
    request: Request<rpc::RegisterProviderIpSourceRequest>,
) -> CarbideResult<Response<rpc::ProviderIpBlock>> {
    log_request_data(&request);
    let r = request.into_inner();
    let source = parse_source(r)?;
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    let source = blocks::register_source(&mut txn, &source).await?;
    txn.commit().await?;
    Ok(Response::new(to_rpc(source)))
}

pub(crate) async fn delete_source(
    api: &Api,
    request: Request<rpc::DeleteProviderIpSourceRequest>,
) -> CarbideResult<Response<()>> {
    log_request_data(&request);
    let id = required_uuid(request.into_inner().id, "source ID")?;
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    blocks::delete_source(&mut txn, id).await?;
    txn.commit().await?;
    Ok(Response::new(()))
}

pub(crate) async fn create_allocation(
    api: &Api,
    request: Request<rpc::CreateProviderIpAllocationRequest>,
) -> CarbideResult<Response<rpc::ProviderIpBlockList>> {
    log_request_data(&request);
    let r = parse_allocation(request.into_inner())?;
    if r.grants
        .iter()
        .any(|g| !g.existing_subnet_ids.is_empty() || !g.existing_vpc_prefix_ids.is_empty())
    {
        return Err(CarbideError::InvalidArgument(
            "existing child IDs are only accepted during import".into(),
        ));
    }
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    let rows = blocks::create_allocation(&mut txn, &r).await?;
    txn.commit().await?;
    Ok(Response::new(list(rows)))
}

pub(crate) async fn import_allocations(
    api: &Api,
    request: Request<rpc::ImportProviderIpAllocationsRequest>,
) -> CarbideResult<Response<rpc::ProviderIpBlockList>> {
    log_request_data(&request);
    let batch = request.into_inner();
    let requests = batch
        .allocations
        .into_iter()
        .map(parse_allocation)
        .collect::<Result<Vec<_>, _>>()?;
    if requests.is_empty()
        || requests
            .iter()
            .flat_map(|a| &a.grants)
            .any(|g| !matches!(g.selection, PrefixSelection::Exact(_)))
    {
        return Err(CarbideError::InvalidArgument(
            "import requires existing allocations with exact CIDRs".into(),
        ));
    }
    if !requests.iter().map(|r| r.id).all_unique() {
        return Err(CarbideError::InvalidArgument(
            "duplicate allocation ID in import".into(),
        ));
    }
    let sources = batch
        .sources
        .into_iter()
        .map(parse_source)
        .collect::<Result<Vec<_>, _>>()?;
    if !sources.is_empty() {
        let grant_sources: HashSet<_> = requests
            .iter()
            .flat_map(|r| r.grants.iter().map(|g| g.source_id))
            .collect();
        if !sources.iter().map(|s| s.id).all_unique()
            || sources.iter().any(|s| !grant_sources.contains(&s.id))
        {
            return Err(CarbideError::InvalidArgument(
                "import sources must be distinct and fund grants in this batch".into(),
            ));
        }
    }
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    let rows = blocks::import_allocations(&mut txn, &requests, &sources).await?;
    txn.commit().await?;
    Ok(Response::new(list(rows)))
}

fn parse_allocation(r: rpc::CreateProviderIpAllocationRequest) -> CarbideResult<AllocationRequest> {
    let id = required_uuid(r.allocation_id, "allocation ID")?;
    if r.grants.is_empty() || r.tenant_organization_id.is_empty() {
        return Err(CarbideError::InvalidArgument(
            "allocation requires a tenant and at least one grant".into(),
        ));
    }
    let mut sources = HashSet::new();
    let mut grants = Vec::with_capacity(r.grants.len());
    for g in r.grants {
        let source_id = required_uuid(g.source_id, "source ID")?;
        let grant_id = required_uuid(g.id, "grant ID")?;
        if grant_id == source_id {
            return Err(CarbideError::InvalidArgument(
                "a grant cannot be its own source".into(),
            ));
        }
        if !sources.insert(source_id) {
            return Err(CarbideError::InvalidArgument(
                "an allocation requires distinct sources".into(),
            ));
        }
        if !g.existing_subnet_ids.iter().all_unique()
            || !g.existing_vpc_prefix_ids.iter().all_unique()
        {
            return Err(CarbideError::InvalidArgument(
                "a grant requires distinct existing child IDs".into(),
            ));
        }
        grants.push(GrantRequest {
            id: grant_id,
            source_id,
            constraint_id: required_uuid(g.constraint_id, "constraint ID")?,
            constraint_type: match rpc::ProviderIpConstraintType::try_from(g.constraint_type) {
                Ok(rpc::ProviderIpConstraintType::Unspecified) => None,
                Ok(rpc::ProviderIpConstraintType::Reserved) => {
                    Some(ProviderIpConstraintType::Reserved)
                }
                Ok(rpc::ProviderIpConstraintType::OnDemand) => {
                    Some(ProviderIpConstraintType::OnDemand)
                }
                Ok(rpc::ProviderIpConstraintType::Preemptible) => {
                    Some(ProviderIpConstraintType::Preemptible)
                }
                Err(_) => {
                    return Err(CarbideError::InvalidArgument(format!(
                        "unknown provider IP constraint type {}",
                        g.constraint_type
                    )));
                }
            },
            selection: selection(g.selection)?,
            existing_subnet_ids: g.existing_subnet_ids,
            existing_vpc_prefix_ids: g.existing_vpc_prefix_ids,
        });
    }
    Ok(AllocationRequest {
        id,
        tenant: r.tenant_organization_id,
        grants,
    })
}

pub(crate) async fn resize(
    api: &Api,
    request: Request<rpc::ResizeProviderIpGrantRequest>,
) -> CarbideResult<Response<rpc::ProviderIpBlock>> {
    log_request_data(&request);
    let r = request.into_inner();
    let id = required_uuid(r.id, "grant ID")?;
    let expected = cidr(&r.expected_prefix)?;
    let length = length(
        r.prefix_length
            .ok_or(CarbideError::MissingArgument("prefix_length"))?,
    )?;
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    let result = blocks::resize(&mut txn, id, &r.tenant_organization_id, expected, length).await?;
    txn.commit().await?;
    Ok(Response::new(to_rpc(result)))
}

pub(crate) async fn delete_allocation(
    api: &Api,
    request: Request<rpc::DeleteProviderIpAllocationRequest>,
) -> CarbideResult<Response<()>> {
    log_request_data(&request);
    let r = request.into_inner();
    let id = required_uuid(r.allocation_id, "allocation ID")?;
    let mut txn = super::tenant_prefix_overlap::begin_locked(api).await?;
    blocks::delete_allocation(&mut txn, id, &r.tenant_organization_id).await?;
    txn.commit().await?;
    Ok(Response::new(()))
}

pub(crate) async fn find_ids(
    api: &Api,
    request: Request<rpc::ProviderIpBlockSearchFilter>,
) -> CarbideResult<Response<rpc::ProviderIpBlockIdList>> {
    log_request_data(&request);
    let r = request.into_inner();
    let allocation = r
        .allocation_id
        .map(|id| required_uuid(Some(id), "allocation ID"))
        .transpose()?;
    let ids = blocks::find_ids(
        &api.database_connection,
        r.tenant_organization_id.as_deref(),
        allocation,
        r.network_segment_id,
        r.vpc_prefix_id,
    )
    .await?;
    Ok(Response::new(rpc::ProviderIpBlockIdList {
        ids: ids.into_iter().map(proto_id).collect(),
    }))
}

pub(crate) async fn find_by_ids(
    api: &Api,
    request: Request<rpc::ProviderIpBlockIdList>,
) -> CarbideResult<Response<rpc::ProviderIpBlockList>> {
    log_request_data(&request);
    let ids = request.into_inner().ids;
    let limit = api.runtime_config.max_find_by_ids as usize;
    if ids.is_empty() {
        return Err(CarbideError::InvalidArgument(
            "at least one ID must be provided".into(),
        ));
    }
    if ids.len() > limit {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {limit} IDs can be accepted"
        )));
    }
    let ids = ids
        .into_iter()
        .map(|id| required_uuid(Some(id), "IP block ID"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Response::new(list(
        blocks::find_by_ids(&api.database_connection, &ids).await?,
    )))
}

pub(crate) async fn create_network_segment(
    api: &Api,
    request: Request<rpc::CreateNetworkSegmentFromIpBlockRequest>,
) -> Result<Response<rpc::NetworkSegment>, Status> {
    log_request_data(&request);
    let r = request.into_inner();
    let segment = r.segment.ok_or(CarbideError::MissingArgument("segment"))?;
    if !segment.prefixes.is_empty()
        || segment.segment_type != rpc::NetworkSegmentType::Tenant as i32
    {
        return Err(CarbideError::InvalidArgument(
            "provider allocation requires a tenant segment with no supplied prefixes".into(),
        )
        .into());
    }
    let grant = required_uuid(r.grant_id, "grant ID")?;
    let length = length(
        r.prefix_length
            .ok_or(CarbideError::MissingArgument("prefix_length"))?,
    )?;
    if !(8..=30).contains(&length) {
        return Err(CarbideError::InvalidArgument(
            "provider subnet prefix length must be 8 through 30".into(),
        )
        .into());
    }
    super::network_segment::create_with_grant(
        api,
        segment,
        super::network_segment::SubnetGrant {
            id: grant,
            length,
            reserve_first: r.reserve_first,
        },
    )
    .await
}

pub(crate) async fn create_vpc_prefix(
    api: &Api,
    request: Request<rpc::CreateVpcPrefixFromIpBlockRequest>,
) -> Result<Response<rpc::VpcPrefix>, Status> {
    log_request_data(&request);
    let r = request.into_inner();
    let prefix = r
        .vpc_prefix
        .ok_or(CarbideError::MissingArgument("vpc_prefix"))?;
    if !prefix.prefix.is_empty() || prefix.config.is_some() || prefix.site_prefix_id.is_some() {
        return Err(CarbideError::InvalidArgument(
            "provider allocation supplies the VPC prefix and SitePrefix".into(),
        )
        .into());
    }
    let grant = required_uuid(r.grant_id, "grant ID")?;
    super::vpc_prefix::create_with_grant(api, prefix, grant, selection(r.selection)?).await
}
