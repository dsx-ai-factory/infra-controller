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

//! Tenant public IP handlers.
//!
//! These own the control-plane object: reserve an address on a VPC, attach it
//! to one private address an instance holds in that VPC, look it up, and
//! release it. When the site configures `internet_links`, an attached public
//! IP also gets an internet link on the DPU that serves the private address,
//! and that DPU renders the 1:1 translation. Without it the object is stored
//! and nothing renders it.

use ::rpc::forge as rpc;
use model::public_ip::{NewPublicIp, PublicIpSearchFilter};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::internet_link;

pub(crate) async fn create(
    api: &Api,
    request: Request<rpc::PublicIpCreationRequest>,
) -> Result<Response<rpc::PublicIp>, Status> {
    log_request_data(&request);

    let new_public_ip = NewPublicIp::try_from(request.into_inner())?;

    // Fail with a clear error when the VPC does not exist, rather than letting
    // the insert trip the foreign key.
    let mut reader = api.db_reader();
    let vpc = db::vpc::find_by_id_including_deleted(reader.as_mut(), new_public_ip.config.vpc_id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "vpc",
            id: new_public_ip.config.vpc_id.to_string(),
        })?;
    // The target with the segment of the interface that holds its address.
    let mut attachment = None;
    if let Some(target) = new_public_ip.config.target {
        let allocation =
            db::instance_address::find_all_by_address(reader.as_mut(), target.private_address)
                .await?
                .into_iter()
                .find(|allocation| {
                    allocation.instance_id == target.instance_id
                        && allocation.vpc_id == new_public_ip.config.vpc_id
                })
                .ok_or_else(|| {
                    CarbideError::FailedPrecondition(format!(
                        "instance {} has no address {} in VPC {}",
                        target.instance_id, target.private_address, new_public_ip.config.vpc_id
                    ))
                })?;
        attachment = Some((target, allocation.segment_id));
    }

    let mut txn = api.txn_begin().await?;
    let public_ip = db::public_ip::create(new_public_ip, &mut txn).await?;
    // A public IP reserved without a target needs no link yet.
    if let Some(config) = &api.runtime_config.internet_links
        && let Some((target, segment_id)) = attachment
    {
        internet_link::allocate_link(&mut txn, config, &vpc, segment_id, target).await?;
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
    let current = db::public_ip::find_by_id_for_update(&mut txn, id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "public ip",
            id: id.to_string(),
        })?;
    db::public_ip::delete(&mut txn, id).await?;
    // Runs without `internet_links` too, so a link from before the section was
    // removed still goes with its last public IP.
    if let Some(target) = current.config.target {
        db::internet_link::release_if_unused(&mut txn, current.config.vpc_id, target.instance_id)
            .await?;
    }
    txn.commit().await?;

    Ok(Response::new(rpc::PublicIpDeletionResult {
        public_ip: Some(rpc::PublicIp::from(current)),
    }))
}
