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
use db::ObjectColumnFilter;
use db::vpc::VpcRowLock;
use ipnetwork::{IpNetwork, Ipv4Network};
use model::public_ip::{NewPublicIp, PublicIpSearchFilter, PublicIpState, PublicIpStatus};
use model::tenant::{InvalidTenantOrg, TenantOrganizationId};
use sqlx::PgConnection;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data, log_tenant_organization_id};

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

    let mut txn = api.txn_begin().await?;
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
    if let Some(instance_id) = new_public_ip.config.target_instance_id {
        check_target(&mut txn, instance_id, vpc_id, &tenant_organization_id).await?;
    }
    if let Some(pool) = pool {
        db::public_ip::lock(&mut txn).await?;
        let address = db::public_ip::lowest_free_address(&mut txn, pool)
            .await?
            .ok_or_else(|| {
                CarbideError::ResourceExhausted(format!(
                    "public_ip_pool {pool} has no free address"
                ))
            })?;
        new_public_ip.config.address = IpNetwork::V4(Ipv4Network::from(address));
    }
    let public_ip = db::public_ip::create(new_public_ip, &mut txn)
        .await
        .map_err(CarbideError::from)?;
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
    let current = db::public_ip::find_by_id_for_update(&mut txn, id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "public ip",
            id: id.to_string(),
        })?;
    // The row goes at once and the reply says deleting: no DPU renders a public IP before the
    // lifecycle step, so nothing has to drop it first.
    db::public_ip::delete(&mut txn, id).await?;
    txn.commit().await?;

    let mut public_ip = current;
    public_ip.status = PublicIpStatus {
        state: PublicIpState::Deleting,
        message: String::new(),
    };
    Ok(Response::new(rpc::PublicIpDeletionResult {
        public_ip: Some(rpc::PublicIp::from(public_ip)),
    }))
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
