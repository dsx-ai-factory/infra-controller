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

use ::db::{DatabaseError, ObjectColumnFilter, vpc_prefix as db};
use ::rpc::forge as rpc;
use ::rpc::forge::PrefixMatchType;
use carbide_network::virtualization::VpcVirtualizationType;
use carbide_resource_pool::remote::RemoteResourcePoolError;
use carbide_resource_pool::{AllocationStatus, ResourcePoolBackendError};
use carbide_uuid::network::NetworkSegmentId;
use ipnetwork::IpNetwork;
use model::network_prefix::{NetworkPrefix, NewNetworkPrefix};
use model::network_segment::{AllocationStrategy, NetworkSegmentType, NewNetworkSegment};
use model::resource_pool::{OwnerType, ResourcePoolError};
use model::site_prefix::{
    SitePrefix, SitePrefixAuthority, SitePrefixLifecycleState, SitePrefixRoutingScope,
};
use model::vpc::capability::NetworkSegmentProperties;
use model::vpc::{Vpc, VpcVirtualizationTypeCapabilities};
use model::vpc_prefix::{self, VpcPrefixAttachment};
use sqlx::PgConnection;
use tonic::{Request, Response, Status};

use crate::api::{Api, log_request_data};
use crate::handlers::network_segment;
use crate::{CarbideError, CarbideResult};

fn contains_prefix(parent: IpNetwork, child: IpNetwork) -> bool {
    match (parent, child) {
        (IpNetwork::V4(parent), IpNetwork::V4(child)) => child.is_subnet_of(parent),
        (IpNetwork::V6(parent), IpNetwork::V6(child)) => child.is_subnet_of(parent),
        _ => false,
    }
}

fn validate_site_prefix_attachment(
    site_prefix: &SitePrefix,
    vpc: &Vpc,
    vpc_prefix: IpNetwork,
) -> Result<(), CarbideError> {
    if site_prefix.status.authority == SitePrefixAuthority::TenantManaged
        && site_prefix
            .config
            .tenant_organization_id
            .as_ref()
            .map(|id| id.as_str())
            != Some(vpc.config.tenant_organization_id.as_str())
    {
        return Err(CarbideError::PermissionDeniedError(format!(
            "SitePrefix {} is not owned by the VPC tenant",
            site_prefix.id
        )));
    }

    if site_prefix.status.lifecycle_state != SitePrefixLifecycleState::Ready {
        return Err(CarbideError::FailedPrecondition(format!(
            "SitePrefix {} is not ready for new VPC prefixes",
            site_prefix.id
        )));
    }

    if site_prefix.config.routing_scope != SitePrefixRoutingScope::DatacenterOnly {
        return Err(CarbideError::FailedPrecondition(format!(
            "SitePrefix {} has an unsupported routing scope",
            site_prefix.id
        )));
    }

    if !super::tenant_prefix_overlap::contains_prefix(site_prefix.config.prefix, vpc_prefix) {
        return Err(CarbideError::InvalidArgument(format!(
            "the VPC prefix {vpc_prefix} is not contained within SitePrefix {} ({})",
            site_prefix.id, site_prefix.config.prefix
        )));
    }

    if site_prefix.status.authority == SitePrefixAuthority::TenantManaged
        && vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn
    {
        return Err(CarbideError::FailedPrecondition(
            "tenant-managed SitePrefixes can only be used by FNN VPCs".to_string(),
        ));
    }

    Ok(())
}

/// `validate_vpc_prefix_overlaps` rejects `candidate` unless every existing
/// overlap passes `pair_is_eligible` and every participating VPC owns exactly
/// one allocation matching its VNI.
///
/// The caller acquires the overlap lock before reading the candidate `Vpc` and
/// any selected `SitePrefix`, so a waiting create sees every competing prefix
/// that committed first.
async fn validate_vpc_prefix_overlaps(
    api: &Api,
    txn: &mut PgConnection,
    candidate: &vpc_prefix::NewVpcPrefix,
    candidate_vpc: &Vpc,
    candidate_site_prefix: Option<&SitePrefix>,
    overlaps: &[vpc_prefix::VpcPrefix],
) -> CarbideResult<()> {
    if overlaps.is_empty() {
        return Ok(());
    }

    // Eligibility changes do not reclassify a row that was created globally.
    if candidate.overlap_vpc_id != Some(candidate.vpc_id)
        || overlaps
            .iter()
            .any(|prefix| prefix.overlap_vpc_id != Some(prefix.vpc_id))
    {
        return Err(super::tenant_prefix_overlap::overlap_error());
    }

    let Some(candidate_site_prefix) = candidate_site_prefix else {
        return Err(super::tenant_prefix_overlap::overlap_error());
    };
    let vpc_ids = overlaps
        .iter()
        .map(|prefix| prefix.vpc_id)
        .collect::<Vec<_>>();
    // VNI changes take this parent lock before updating status or allocations.
    // Allocation row locks alone cannot prevent a second allocation appearing.
    let vpcs = ::db::vpc::find_by_with_lock(
        &mut *txn,
        ObjectColumnFilter::List(::db::vpc::IdColumn, &vpc_ids),
        ::db::vpc::VpcRowLock::Mutation,
    )
    .await?
    .into_iter()
    .map(|vpc| (vpc.id, vpc))
    .collect::<HashMap<_, _>>();
    let Some(site_prefix_ids) = overlaps
        .iter()
        .map(|prefix| prefix.site_prefix_id)
        .collect::<Option<Vec<_>>>()
    else {
        return Err(super::tenant_prefix_overlap::overlap_error());
    };
    let site_prefixes = ::db::site_prefix::find_by_ids(&mut *txn, &site_prefix_ids)
        .await?
        .into_iter()
        .map(|site_prefix| (site_prefix.id, site_prefix))
        .collect::<HashMap<_, _>>();

    for existing in overlaps {
        let Some(existing_vpc) = vpcs.get(&existing.vpc_id) else {
            return Err(super::tenant_prefix_overlap::overlap_error());
        };
        let Some(existing_site_prefix) = existing
            .site_prefix_id
            .and_then(|id| site_prefixes.get(&id))
        else {
            return Err(super::tenant_prefix_overlap::overlap_error());
        };
        if !super::tenant_prefix_overlap::pair_is_eligible(
            &api.runtime_config,
            super::tenant_prefix_overlap::VpcPrefixParticipant {
                prefix: candidate.config.prefix,
                is_deleted: false,
                vpc: candidate_vpc,
                site_prefix: candidate_site_prefix,
            },
            super::tenant_prefix_overlap::VpcPrefixParticipant {
                prefix: existing.config.prefix,
                is_deleted: existing.deleted.is_some(),
                vpc: existing_vpc,
                site_prefix: existing_site_prefix,
            },
        ) {
            return Err(super::tenant_prefix_overlap::overlap_error());
        }
    }

    for vpc in std::iter::once(candidate_vpc).chain(vpcs.values()) {
        validate_overlap_vni(api, txn, vpc).await?;
    }

    Ok(())
}

/// Prefix reuse requires exactly one owned VNI matching the active VNI.
/// An unfinished release in any generation can still leave old routes present;
/// unused Pending or cancelling attempts do not change serving ownership.
/// Remote attachment already checked its original accepted eligibility.
/// The caller holds the VPC mutation lock until the prefix write completes.
pub(super) async fn validate_overlap_vni(
    api: &Api,
    txn: &mut PgConnection,
    vpc: &Vpc,
) -> CarbideResult<()> {
    let owner_id = vpc.id.to_string();
    if api
        .resource_pool_registry
        .cleanup_status(txn, OwnerType::Vpc, &owner_id, super::vni::VNI_SLOT)
        .await?
        .release_requested
    {
        return Err(super::tenant_prefix_overlap::overlap_error());
    }
    let mut allocation = None;
    for pool in [
        &api.common_pools.ethernet.pool_vpc_vni,
        &api.common_pools.ethernet.pool_external_vpc_vni,
    ] {
        for state in api
            .resource_pool_registry
            .inspect_allocations(pool, txn, OwnerType::Vpc, &owner_id, super::vni::VNI_SLOT)
            .await
            .map_err(|error| map_overlap_allocation_error(vpc.id, error))?
        {
            match state {
                AllocationStatus::Attached { value } => {
                    if allocation.replace(value).is_some() {
                        return Err(super::tenant_prefix_overlap::overlap_error());
                    }
                }
                AllocationStatus::ReleaseRequested { .. } => {
                    return Err(super::tenant_prefix_overlap::overlap_error());
                }
                AllocationStatus::Pending | AllocationStatus::CancelRequested => {}
            }
        }
    }
    if allocation.is_none() || allocation != vpc.status.vni {
        return Err(super::tenant_prefix_overlap::overlap_error());
    }
    Ok(())
}

/// Preserve ownership-corruption rejection without hiding binding or SQL failures.
fn map_overlap_allocation_error(
    vpc_id: carbide_uuid::vpc::VpcId,
    error: ResourcePoolBackendError,
) -> CarbideError {
    let invalid_allocation = matches!(
        &error,
        ResourcePoolBackendError::Database(
            DatabaseError::ResourcePoolError(ResourcePoolError::Parse { .. })
                | DatabaseError::FailedPrecondition(_)
        ) | ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::InvalidRecord(_) | RemoteResourcePoolError::Value(_)
        ) | ResourcePoolBackendError::Value(_)
    );
    if invalid_allocation {
        tracing::warn!(%vpc_id, %error, "invalid VNI allocation for prefix overlap");
        super::tenant_prefix_overlap::overlap_error()
    } else {
        error.into()
    }
}

/// `adoptable_segment_prefixes` returns direct Tenant prefixes the `VpcPrefix`
/// may adopt.
///
/// A direct prefix on another VPC or a non-Tenant segment cannot be linked to
/// this `VpcPrefix`, so the request is rejected without identifying its owner.
fn adoptable_segment_prefixes(
    overlaps: Vec<db::OverlappingSegmentPrefix>,
    candidate: &vpc_prefix::NewVpcPrefix,
) -> CarbideResult<Vec<NetworkPrefix>> {
    let mut adoptable = Vec::with_capacity(overlaps.len());
    for overlap in overlaps {
        // Preserve global VPC prefixes over VPC-less Admin and HostInband
        // networks. Parented children must still participate in admission.
        if candidate.overlap_vpc_id.is_none()
            && overlap.vpc_id.is_none()
            && overlap.prefix.vpc_prefix_id.is_none()
        {
            continue;
        }
        if overlap.prefix.vpc_prefix_id.is_some()
            || overlap.vpc_id != Some(candidate.vpc_id)
            || overlap.segment_type != NetworkSegmentType::Tenant
        {
            return Err(super::tenant_prefix_overlap::overlap_error());
        }
        adoptable.push(overlap.prefix);
    }
    Ok(adoptable)
}

pub(crate) async fn create(
    api: &Api,
    request: Request<rpc::VpcPrefixCreationRequest>,
) -> Result<Response<rpc::VpcPrefix>, Status> {
    log_request_data(&request);

    let mut new_prefix = vpc_prefix::NewVpcPrefix::try_from(request.into_inner())?;

    // Validate that the new VPC prefix is in canonical form (no bits set to
    // 1 after the prefix).
    let canonical_address = new_prefix.config.prefix.network();
    let prefix_address = new_prefix.config.prefix.ip();
    if canonical_address != prefix_address {
        let prefix_len = new_prefix.config.prefix.prefix();
        let msg = format!(
            "IP prefixes must be in canonical format. This prefix should be \
            specified as {canonical_address}/{prefix_len} and not \
            {prefix_address}/{prefix_len}."
        );
        return Err(CarbideError::InvalidArgument(msg).into());
    }

    let mut txn = api.txn_begin().await?;
    ::db::tenant_prefix_overlap::lock_checks(&mut txn).await?;

    // Resolve and lock the exact SitePrefix before locking the VPC. The shared
    // row lock permits concurrent child creation but conflicts with retirement
    // and configured-prefix reconciliation, which use FOR UPDATE.
    let selected_site_prefix = if let Some(site_prefix_id) = new_prefix.site_prefix_id {
        Some(
            ::db::site_prefix::find_by_id_for_vpc_prefix_attachment(&mut txn, site_prefix_id)
                .await?
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "site prefix",
                    id: site_prefix_id.to_string(),
                })?,
        )
    } else {
        // Reconciliation uses the corresponding exclusive namespace lock.
        // Take the shared form before reading so a concurrent first operator
        // root cannot be missed when there is not yet a row to lock.
        ::db::site_prefix::lock_operator_managed_site_prefix_attachments(&mut txn).await?;
        let mut candidates =
            ::db::site_prefix::find_legacy_operator_managed_for_vpc_prefix_attachment(
                &mut txn,
                new_prefix.config.prefix,
            )
            .await?;
        match candidates.len() {
            0 => {
                let vpc = ::db::vpc::find_by(
                    &mut txn,
                    ObjectColumnFilter::One(::db::vpc::IdColumn, &new_prefix.vpc_id),
                )
                .await?
                .pop()
                .ok_or_else(|| CarbideError::NotFoundError {
                    kind: "vpc",
                    id: new_prefix.vpc_id.to_string(),
                })?;
                ::db::site_prefix::lock_tenant_site_prefix_attachments(
                    &vpc.config.tenant_organization_id,
                    &mut txn,
                )
                .await?;
                let tenant_managed =
                    ::db::site_prefix::find_containing_tenant_managed_for_vpc_prefix_attachment(
                        &mut txn,
                        new_prefix.config.prefix,
                        &vpc.config.tenant_organization_id,
                    )
                    .await?;
                if !tenant_managed.is_empty() {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "the VPC prefix {} is contained by a tenant-managed SitePrefix; specify site_prefix_id explicitly",
                        new_prefix.config.prefix
                    ))
                    .into());
                }
                None
            }
            // Preserve the legacy configured-root behavior. A caller omitting
            // the ID attaches to its unique operator root even if the tenant
            // also owns a containing root; tenant-managed roots are explicit.
            1 => candidates.pop(),
            count => {
                return Err(CarbideError::FailedPrecondition(format!(
                    "the VPC prefix {} has {count} containing operator-managed SitePrefixes; specify site_prefix_id explicitly",
                    new_prefix.config.prefix
                ))
                .into());
            }
        }
    };

    let vpcs = ::db::vpc::find_by_with_lock(
        txn.as_mut(),
        ObjectColumnFilter::One(::db::vpc::IdColumn, &new_prefix.vpc_id),
        ::db::vpc::VpcRowLock::Mutation,
    )
    .await?;
    let vpc = vpcs.first().ok_or_else(|| CarbideError::NotFoundError {
        kind: "vpc",
        id: new_prefix.vpc_id.to_string(),
    })?;

    if let Some(ref site_prefix) = selected_site_prefix {
        validate_site_prefix_attachment(site_prefix, vpc, new_prefix.config.prefix)?;
        new_prefix.site_prefix_id = Some(site_prefix.id);
    } else {
        let prefix = new_prefix.config.prefix;
        if let Some(ref site_prefixes) = api.eth_data.site_fabric_prefixes
            && !site_prefixes.contains(prefix)
        {
            return Err(CarbideError::InvalidArgument(format!(
                "the VPC prefix {prefix} is not contained within the site fabric prefixes"
            ))
            .into());
        }
        // A replica can still have the old config after another replica
        // retires its roots. Do not reopen that space as rootless, but preserve
        // the preceding tenant-parent hint and configured-range validation.
        if !api.runtime_config.site_fabric_prefixes.is_empty() {
            return Err(CarbideError::FailedPrecondition(format!(
                "the VPC prefix {prefix} has no containing operator-managed SitePrefix"
            ))
            .into());
        }
    }

    if new_prefix.config.prefix.is_ipv6() {
        vpc.config
            .network_virtualization_type
            .ensure_supports_ipv6_prefix()
            .map_err(CarbideError::from)?;
    }
    let expected_vpc_version = vpc.version;

    new_prefix.overlap_vpc_id = selected_site_prefix.as_ref().and_then(|site_prefix| {
        super::tenant_prefix_overlap::vpc_prefix_overlap_scope(
            &api.runtime_config,
            site_prefix,
            vpc,
            new_prefix.config.prefix,
        )
    });

    let conflicting_vpc_prefixes = db::probe(new_prefix.config.prefix, &mut txn).await?;
    validate_vpc_prefix_overlaps(
        api,
        &mut txn,
        &new_prefix,
        vpc,
        selected_site_prefix.as_ref(),
        &conflicting_vpc_prefixes,
    )
    .await?;

    super::vpc_peering::validate_prefix_attachment(
        api,
        &mut txn,
        new_prefix.vpc_id,
        new_prefix.config.prefix,
    )
    .await?;

    let segment_prefixes = db::probe_segment_prefixes(new_prefix.config.prefix, &mut txn).await?;
    let segment_prefixes = adoptable_segment_prefixes(segment_prefixes, &new_prefix)?;

    // Check that the network segment prefixes we found can actually fit into
    // this new VPC prefix container.
    if let Some(larger_segment_prefix) = segment_prefixes.iter().find(|segment_prefix| {
        let segment_prefix_len = segment_prefix.prefix.prefix();
        let vpc_prefix_len = new_prefix.config.prefix.prefix();
        segment_prefix_len < vpc_prefix_len
    }) {
        let msg = format!(
            "The requested VPC prefix ({vpc_prefix}) is too small to contain \
            an existing network segment prefix ({larger_segment_prefix})",
            vpc_prefix = new_prefix.config.prefix,
            larger_segment_prefix = larger_segment_prefix.prefix,
        );
        return Err(CarbideError::InvalidArgument(msg).into());
    }

    new_prefix
        .metadata
        .validate(true)
        .map_err(CarbideError::from)?;

    if new_prefix.attachment == VpcPrefixAttachment::L2 {
        validate_l2_attachment(vpc, new_prefix.config.prefix)?;
    }

    let attachment = new_prefix.attachment;
    let vpc_prefix = db::persist(new_prefix, expected_vpc_version, &mut txn).await?;
    let vpc_prefix_id = vpc_prefix.id;
    let vpc_prefix_network = vpc_prefix.config.prefix;

    // Associate all of the network segment prefixes with the new VPC prefix.
    for mut segment_prefix in segment_prefixes {
        ::db::network_prefix::set_vpc_prefix(
            &mut segment_prefix,
            &mut txn,
            &vpc_prefix_id,
            &vpc_prefix_network,
        )
        .await?;
    }

    if attachment == VpcPrefixAttachment::L2 {
        let l2_segment = create_l2_segment_for_prefix(
            api,
            &mut txn,
            vpc,
            vpc_prefix_id,
            vpc_prefix_network,
            &vpc_prefix.metadata.name,
        )
        .await?;
        db::set_l2_network_segment_id(&mut txn, &vpc_prefix_id, l2_segment.id).await?;
    }

    // Reload through the normal read path so create responses include computed utilization stats.
    let vpc_prefix = db::get_by_id(
        &mut txn,
        ObjectColumnFilter::One(db::IdColumn, &vpc_prefix_id),
        model::DeletedFilter::Exclude,
    )
    .await?
    .pop()
    .ok_or_else(|| {
        CarbideError::internal(format!("created VPC prefix {vpc_prefix_id} was not found"))
    })?;

    txn.commit().await?;

    Ok(tonic::Response::new(vpc_prefix.into()))
}

/// Rejects L2 attachment outside FNN or with Tenant-forbidden prefix lengths.
fn validate_l2_attachment(vpc: &Vpc, prefix: IpNetwork) -> Result<(), CarbideError> {
    if vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn {
        return Err(CarbideError::FailedPrecondition(
            "VpcPrefix attachment=L2 requires an FNN VPC".to_string(),
        ));
    }
    let too_narrow = match prefix {
        IpNetwork::V4(v4) => v4.prefix() >= 31,
        IpNetwork::V6(v6) => v6.prefix() >= 127,
    };
    if too_narrow {
        return Err(CarbideError::InvalidArgument(
            "IPv4 prefix /31 and /32 (or IPv6 /127 and /128) are not allowed for L2 VPC prefixes"
                .to_string(),
        ));
    }
    Ok(())
}

/// Creates the stretchable Tenant segment owned by an L2 VPC prefix.
async fn create_l2_segment_for_prefix(
    api: &Api,
    txn: &mut sqlx::PgTransaction<'_>,
    vpc: &Vpc,
    vpc_prefix_id: carbide_uuid::vpc::VpcPrefixId,
    prefix: IpNetwork,
    prefix_name: &str,
) -> Result<model::network_segment::NetworkSegment, CarbideError> {
    let gateway = match prefix {
        IpNetwork::V4(_) => Some(prefix.network()),
        IpNetwork::V6(_) => None,
    };
    let ns = NewNetworkSegment {
        id: NetworkSegmentId::new(),
        name: format!("vpc_prefix_l2_{prefix_name}"),
        subdomain_id: None,
        vpc_id: Some(vpc.id),
        mtu: 9000,
        prefixes: vec![NewNetworkPrefix {
            prefix,
            gateway,
            dhcpv6_link_address: None,
            // Reserve enough addresses for SVI allocation on FNN stretchable segments.
            num_reserved: 3,
        }],
        vlan_id: None,
        vni: None,
        segment_type: NetworkSegmentType::Tenant,
        can_stretch: Some(true),
        allocation_strategy: AllocationStrategy::Dynamic,
        infer_slaac_eui64_addresses: false,
    };
    let allocate_svi = vpc
        .config
        .network_virtualization_type
        .allocates_svi_for(&ns);
    // Start Ready so Instance attach can reuse the segment before the controller runs.
    let mut segment = network_segment::save(api, txn, ns, true, allocate_svi).await?;
    for segment_prefix in &mut segment.prefixes {
        ::db::network_prefix::set_vpc_prefix(
            segment_prefix,
            txn.as_mut(),
            &vpc_prefix_id,
            &prefix,
        )
        .await?;
    }
    Ok(segment)
}

pub(crate) async fn search(
    api: &Api,
    request: Request<rpc::VpcPrefixSearchQuery>,
) -> Result<Response<rpc::VpcPrefixIdList>, Status> {
    log_request_data(&request);
    let rpc::VpcPrefixSearchQuery {
        vpc_id,
        tenant_prefix_id,
        name,
        prefix_match,
        prefix_match_type,
        deleted,
        site_prefix_id,
    } = request.into_inner();

    // We don't have tenant prefixes in this version, so searching against them
    // isn't allowed.
    tenant_prefix_id
        .map(|_| -> Result<(), CarbideError> {
            Err(CarbideError::InvalidArgument(
                "searching on tenant_prefix_id is currently unsupported".to_owned(),
            ))
        })
        .transpose()?;

    // If prefix_match was specified, we'll combine it with prefix_match_type to
    // determine the match semantics.
    let prefix_match = prefix_match
        .map(|prefix| -> Result<_, CarbideError> {
            let prefix =
                IpNetwork::try_from(prefix.as_str()).map_err(CarbideError::NetworkParseError)?;
            let prefix_match_type = prefix_match_type
                .ok_or_else(|| CarbideError::MissingArgument("prefix_match_type"))?;
            let prefix_match_type = PrefixMatchType::try_from(prefix_match_type).map_err(|_e| {
                CarbideError::InvalidArgument(format!(
                    "unknown PrefixMatchType value: {prefix_match_type}"
                ))
            })?;
            use model::vpc_prefix::PrefixMatch;
            let prefix_match = match prefix_match_type {
                PrefixMatchType::PrefixExact => PrefixMatch::Exact(prefix),
                PrefixMatchType::PrefixContains => PrefixMatch::Contains(prefix),
                PrefixMatchType::PrefixContainedBy => PrefixMatch::ContainedBy(prefix),
            };
            Ok(prefix_match)
        })
        .transpose()?;

    let vpc_prefix_ids = db::search(
        api.pg_pool(),
        vpc_prefix::VpcPrefixSearch {
            vpc_id,
            site_prefix_id,
            name,
            prefix_match,
            deleted_filter: model::DeletedFilter::from(deleted),
        },
    )
    .await?;

    Ok(tonic::Response::new(rpc::VpcPrefixIdList {
        vpc_prefix_ids,
    }))
}

pub(crate) async fn get(
    api: &Api,
    request: Request<rpc::VpcPrefixGetRequest>,
) -> Result<Response<rpc::VpcPrefixList>, Status> {
    log_request_data(&request);

    let rpc::VpcPrefixGetRequest {
        vpc_prefix_ids,
        deleted,
    } = request.into_inner();
    if vpc_prefix_ids.len() > (api.runtime_config.max_find_by_ids as usize) {
        let msg = format!(
            "Too many VPC prefix IDs were specified (the limit is {maximum})",
            maximum = api.runtime_config.max_find_by_ids,
        );
        return Err(CarbideError::InvalidArgument(msg).into());
    }

    let vpc_prefixes = db::get_by_id(
        &mut api.db_reader(),
        ObjectColumnFilter::List(db::IdColumn, vpc_prefix_ids.as_slice()),
        model::DeletedFilter::from(deleted),
    )
    .await?;

    let vpc_prefixes: Vec<_> = vpc_prefixes.into_iter().map(rpc::VpcPrefix::from).collect();
    Ok(tonic::Response::new(rpc::VpcPrefixList { vpc_prefixes }))
}

/// Finds controller state-history records for VPC prefixes.
pub(crate) async fn find_state_histories(
    api: &Api,
    request: Request<rpc::VpcPrefixStateHistoriesRequest>,
) -> Result<Response<rpc::StateHistories>, Status> {
    log_request_data(&request);

    // Extract and validate the requested VPC prefix IDs before querying.
    let vpc_prefix_ids = request.into_inner().vpc_prefix_ids;
    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if vpc_prefix_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if vpc_prefix_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    // Fetch state-history rows through the generic state-history DB API.
    let results = ::db::state_history::find_by_object_ids(
        api.pg_pool(),
        ::db::state_history::StateHistoryTableId::VpcPrefix,
        &vpc_prefix_ids,
    )
    .await?;

    // Re-key the DB records into the generic RPC response shape.
    let mut response = rpc::StateHistories::default();
    for (vpc_prefix_id, records) in results {
        response.histories.insert(
            vpc_prefix_id,
            rpc::StateHistoryRecords {
                records: records.into_iter().map(Into::into).collect(),
            },
        );
    }

    Ok(tonic::Response::new(response))
}

pub(crate) async fn update(
    api: &Api,
    request: Request<rpc::VpcPrefixUpdateRequest>,
) -> Result<Response<rpc::VpcPrefix>, Status> {
    log_request_data(&request);

    let update_prefix = vpc_prefix::UpdateVpcPrefix::try_from(request.into_inner())?;

    let mut txn = api.txn_begin().await?;

    update_prefix
        .metadata
        .validate(true)
        .map_err(CarbideError::from)?;

    let updated = db::update(&update_prefix, &mut txn).await?;

    txn.commit().await?;

    Ok(tonic::Response::new(updated.into()))
}

pub(crate) async fn delete(
    api: &Api,
    request: Request<rpc::VpcPrefixDeletionRequest>,
) -> Result<Response<rpc::VpcPrefixDeletionResult>, Status> {
    log_request_data(&request);

    let delete_prefix = vpc_prefix::DeleteVpcPrefix::try_from(request.into_inner())?;

    let mut txn = api.txn_begin().await?;

    // Load the active prefix so repeat deletes preserve current NotFound
    // behavior unless the DB layer deliberately makes soft-delete idempotent.
    let vpc_prefixes = db::get_by_id(
        &mut txn,
        ObjectColumnFilter::One(db::IdColumn, &delete_prefix.id),
        model::DeletedFilter::Exclude,
    )
    .await?;
    let vpc_prefix = vpc_prefixes
        .first()
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "vpc_prefix",
            id: delete_prefix.id.to_string(),
        })?;

    let vpcs = ::db::vpc::find_by_with_lock(
        txn.as_mut(),
        ObjectColumnFilter::One(::db::vpc::IdColumn, &vpc_prefix.vpc_id),
        ::db::vpc::VpcRowLock::Mutation,
    )
    .await?;
    let vpc = vpcs.first().ok_or_else(|| CarbideError::NotFoundError {
        kind: "vpc",
        id: vpc_prefix.vpc_id.to_string(),
    })?;

    // Mark the prefix deleted and let the lifecycle controller wait for any
    // network-prefix references to drain before hard-deleting the row.
    db::mark_as_deleted(&delete_prefix, vpc.version, &mut txn).await?;

    txn.commit().await?;

    Ok(tonic::Response::new(rpc::VpcPrefixDeletionResult {}))
}

#[cfg(test)]
mod allocation_error_tests {
    use carbide_resource_pool::ResourcePoolRegistryError;
    use carbide_test_support::value_scenarios;

    use super::*;

    /// Binding failures stay actionable; malformed ownership remains ineligible.
    #[test]
    fn prefix_allocation_errors_preserve_configuration_failures() {
        let id = carbide_uuid::vpc::VpcId::new();
        value_scenarios!(run = |error| Status::from(map_overlap_allocation_error(id, error)).code();
            "distinct error sources" {
                ResourcePoolBackendError::Registry(ResourcePoolRegistryError::UnsupportedAuthority {
                    name: "vpc-vni".into(),
                }) => tonic::Code::FailedPrecondition,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord("missing assignment"))
                    => tonic::Code::InvalidArgument,
            }
        );
    }
}
