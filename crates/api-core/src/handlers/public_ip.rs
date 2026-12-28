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

use ::rpc::errors::RpcDataConversionError;
use ::rpc::forge as rpc;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, Utc};
use db::ObjectColumnFilter;
use db::vpc::VpcRowLock;
use ipnetwork::{IpNetwork, Ipv4Network};
use model::public_ip::{NewPublicIp, PublicIpSearchFilter, PublicIpState, PublicIpStatus};
use model::tenant::{InvalidTenantOrg, TenantOrganizationId};
use model::vpc::Vpc;
use sqlx::PgConnection;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data, log_tenant_organization_id};
use crate::cfg::file::{CarbideConfig, PublicIpPlacement};
use crate::handlers::{gw_slot, tray_internet};

pub(crate) async fn create(
    api: &Api,
    request: Request<rpc::PublicIpCreationRequest>,
) -> Result<Response<rpc::PublicIp>, Status> {
    log_request_data(&request);

    let mut request = request.into_inner();
    log_tenant_organization_id(&request.tenant_organization_id);
    let tenant_organization_id: TenantOrganizationId = request
        .tenant_organization_id
        .parse()
        .map_err(|e: InvalidTenantOrg| {
            CarbideError::from(RpcDataConversionError::InvalidTenantOrg(e.to_string()))
        })?;
    // No address: Core takes one from the site's pool, under the allocation lock below. The
    // pool's network address stands in until then so the request converts.
    let pool = if request.address.is_empty() {
        Some(api.runtime_config.public_ip_pool.ok_or_else(|| {
            CarbideError::InvalidArgument(
                "a public IP needs an address unless the site has a public_ip_pool".to_string(),
            )
        })?)
    } else {
        None
    };
    if let Some(pool) = pool {
        request.address = format!("{}/32", pool.network());
    }
    let mut new_public_ip = NewPublicIp::try_from(request)?;
    let vpc_id = new_public_ip.config.vpc_id;

    let config = &api.runtime_config;
    if let IpNetwork::V4(address) = new_public_ip.config.address
        && let Some(tray) = &config.tray_internet
    {
        for (name, link_space) in [
            ("link_pool", Some(tray.link_pool)),
            ("egress_pool", tray.egress_pool),
        ] {
            if link_space.is_some_and(|link_space| link_space.contains(address.ip())) {
                return Err(CarbideError::InvalidArgument(format!(
                    "address {address} is in tray_internet.{name}"
                ))
                .into());
            }
        }
    }
    let target_instance_id = new_public_ip.config.target_instance_id;

    let mut txn = api.txn_begin().await?;
    if config.public_ip_placement == PublicIpPlacement::Gw {
        // Taken before the VPC lock, like every prefix writer: the VPC must not
        // come to share address space before its slots commit.
        db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    }
    // The row lock serializes with a VPC delete, which is refused while public IPs exist.
    let vpc = db::vpc::find_by_with_lock(
        &mut txn,
        ObjectColumnFilter::One(db::vpc::IdColumn, &vpc_id),
        VpcRowLock::Mutation,
    )
    .await?
    .pop()
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "vpc",
        id: vpc_id.to_string(),
    })?;
    if vpc.config.tenant_organization_id != tenant_organization_id.as_str() {
        return Err(CarbideError::InvalidArgument(format!(
            "VPC `{vpc_id}` is not owned by tenant `{tenant_organization_id}`"
        ))
        .into());
    }
    check_internet_routing(config, &vpc)?;
    if let Some(instance_id) = target_instance_id {
        if config.public_ip_placement == PublicIpPlacement::Tray {
            // An instance delete releases the instance's links under the same lock, so it either
            // sees the link allocated below or this check sees the instance gone.
            db::tray_internet_link::lock(&mut txn).await?;
        }
        check_target(&mut txn, instance_id, vpc_id, &tenant_organization_id).await?;
    }
    // Address holds are written and read under this lock, so no other VPC takes an address
    // before its release committed the hold.
    db::public_ip::lock(&mut txn).await?;
    let reuse_cutoff = reuse_cutoff(config);
    db::public_address_hold::remove_ended(&mut txn, reuse_cutoff).await?;
    if let Some(pool) = pool {
        let address = db::public_ip::lowest_free_address(&mut txn, pool, reuse_cutoff)
            .await?
            .ok_or_else(|| {
                CarbideError::ResourceExhausted(format!(
                    "public_ip_pool {pool} has no free address"
                ))
            })?;
        new_public_ip.config.address = IpNetwork::V4(Ipv4Network::from(address));
    } else if db::public_address_hold::keeps_from(
        &mut txn,
        new_public_ip.config.address,
        vpc_id,
        reuse_cutoff,
    )
    .await?
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "address {} was released a short while ago and cannot be taken yet",
            new_public_ip.config.address.ip()
        ))
        .into());
    }
    let public_ip = db::public_ip::create(new_public_ip, &mut txn)
        .await
        .map_err(CarbideError::from)?;
    match (config.public_ip_placement, &config.tray_internet) {
        (PublicIpPlacement::Gw, _) => {
            gw_slot::assign_internet_slots(&mut txn, config, &vpc).await?;
        }
        // A public IP reserved without a target needs no link yet.
        (PublicIpPlacement::Tray, Some(tray)) => {
            if let Some(instance_id) = target_instance_id {
                tray_internet::allocate_link(&mut txn, tray, instance_id, vpc_id).await?;
            }
        }
        (PublicIpPlacement::Tray, None) => {}
    }
    txn.commit().await?;

    Ok(Response::new(rpc::PublicIp::from(public_ip)))
}

pub(crate) async fn find_ids(
    api: &Api,
    request: Request<rpc::PublicIpSearchFilter>,
) -> Result<Response<rpc::PublicIpIdList>, Status> {
    log_request_data(&request);

    let filter: PublicIpSearchFilter = request.into_inner().try_into()?;
    let public_ip_ids = db::public_ip::find_ids(&api.database_connection, filter).await?;

    Ok(Response::new(rpc::PublicIpIdList { public_ip_ids }))
}

pub(crate) async fn find_by_ids(
    api: &Api,
    request: Request<rpc::PublicIpsByIdsRequest>,
) -> Result<Response<rpc::PublicIpList>, Status> {
    log_request_data(&request);

    let public_ip_ids = request.into_inner().public_ip_ids;
    if public_ip_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }
    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if public_ip_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    }

    let mut reader = api.db_reader();
    let public_ips = db::public_ip::find_by_ids(reader.as_mut(), &public_ip_ids).await?;
    let public_ips = public_ips.into_iter().map(rpc::PublicIp::from).collect();

    Ok(Response::new(rpc::PublicIpList { public_ips }))
}

pub(crate) async fn delete(
    api: &Api,
    request: Request<rpc::PublicIpDeletionRequest>,
) -> Result<Response<rpc::PublicIpDeletionResult>, Status> {
    log_request_data(&request);

    let id = request
        .into_inner()
        .id
        .ok_or(CarbideError::MissingArgument("id"))?;

    let mut txn = api.txn_begin().await?;
    // The same order as a create: the link lock, then the pool lock that address holds are
    // written under.
    db::tray_internet_link::lock(&mut txn).await?;
    db::public_ip::lock(&mut txn).await?;
    let current = db::public_ip::find_by_id_for_update(&mut txn, id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "public ip",
            id: id.to_string(),
        })?;
    if current.deleted.is_some() {
        txn.commit().await?;
        return Ok(Response::new(rpc::PublicIpDeletionResult {
            public_ip: Some(rpc::PublicIp::from(current)),
        }));
    }
    db::public_ip::mark_deleted(&mut txn, id).await?;
    // The DPUs that rendered the address may still translate and announce it. The hold keeps it
    // from other VPCs until they applied a config without it.
    db::public_address_hold::hold(
        &mut txn,
        current.config.address,
        current.config.vpc_id,
        current.config.target_instance_id,
    )
    .await?;
    // Both run in either placement, so links and slots from before a placement
    // change still go with their last public IP.
    if let Some(instance_id) = current.config.target_instance_id {
        db::tray_internet_link::release_if_unused(&mut txn, current.config.vpc_id, instance_id)
            .await?;
    }
    gw_slot::release_internet_slots_if_unused(&mut txn, current.config.vpc_id).await?;
    txn.commit().await?;
    crate::public_ip_controller::wake(&api.database_connection, [id]).await;

    let mut public_ip = current;
    public_ip.status = PublicIpStatus {
        state: PublicIpState::Deleting,
        message: String::new(),
    };
    Ok(Response::new(rpc::PublicIpDeletionResult {
        public_ip: Some(rpc::PublicIp::from(public_ip)),
    }))
}

/// Holds made after this time still keep their address from other VPCs.
fn reuse_cutoff(config: &CarbideConfig) -> DateTime<Utc> {
    chrono::TimeDelta::from_std(config.public_address_reuse_delay)
        .ok()
        .and_then(|delay| Utc::now().checked_sub_signed(delay))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// Refuses a VPC whose routing may already carry a default route from a
/// gateway the site built, which the internet path would replace: its routing
/// profile is not in `internet_routing_profiles`, or it overrides its
/// route-target imports.
fn check_internet_routing(config: &CarbideConfig, vpc: &Vpc) -> Result<(), CarbideError> {
    let profile = vpc.config.routing_profile_type.as_deref();
    if !profile.is_some_and(|profile| {
        config
            .internet_routing_profiles
            .iter()
            .any(|listed| listed == profile)
    }) {
        return Err(CarbideError::FailedPrecondition(format!(
            "VPC {} has routing profile {}, which is not in the site's internet_routing_profiles",
            vpc.id,
            profile.unwrap_or("none")
        )));
    }
    if vpc
        .config
        .routing_profile_overrides
        .as_ref()
        .is_some_and(|overrides| overrides.route_target_imports.is_some())
    {
        return Err(CarbideError::FailedPrecondition(format!(
            "VPC {} overrides its route-target imports and cannot have public IPs",
            vpc.id
        )));
    }
    Ok(())
}

/// Rejects a target instance that does not exist, belongs to another tenant or has no interface
/// in `vpc_id`.
async fn check_target(
    txn: &mut PgConnection,
    instance_id: InstanceId,
    vpc_id: VpcId,
    tenant_organization_id: &TenantOrganizationId,
) -> Result<(), CarbideError> {
    let instance = db::instance::find_by_id(&mut *txn, instance_id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "instance",
            id: instance_id.to_string(),
        })?;
    if &instance.config.tenant.tenant_organization_id != tenant_organization_id {
        return Err(CarbideError::InvalidArgument(format!(
            "instance `{instance_id}` is not owned by tenant `{tenant_organization_id}`"
        )));
    }
    for interface in &instance.config.network.interfaces {
        let Some(segment_id) = interface.network_segment_id else {
            continue;
        };
        if db::vpc::find_by_segment(&mut *txn, segment_id)
            .await?
            .is_some_and(|vpc| vpc.id == vpc_id)
        {
            return Ok(());
        }
    }
    Err(CarbideError::InvalidArgument(format!(
        "instance `{instance_id}` is not in VPC `{vpc_id}`"
    )))
}
