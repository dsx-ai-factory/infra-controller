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

use ::rpc::forge as rpc;
use carbide_ib_fabric::errors::IbError;
use carbide_ib_fabric::ib::GetPartitionOptions;
use db::db_read::DbReader;
use model::ib_fabric::{PkeyRange, PkeyRangeError, added_pkeys};
use model::resource_pool::{ResourcePool, ResourcePoolDef, ResourcePoolType};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::resource_pool::growth_error_status;

pub(crate) fn find_ids(
    api: &Api,
    request: Request<rpc::IbFabricSearchFilter>,
) -> Result<Response<rpc::IbFabricIdList>, Status> {
    log_request_data(&request);

    let _filter = request.into_inner();

    let config = api.ib_fabric_manager.get_config();
    let fabrics = config.endpoints.into_keys().collect();

    Ok(Response::new(rpc::IbFabricIdList {
        ib_fabric_ids: fabrics,
    }))
}

pub(crate) async fn find_by_ids(
    api: &Api,
    request: Request<rpc::IbFabricsByIdsRequest>,
) -> Result<Response<rpc::IbFabricList>, Status> {
    log_request_data(&request);

    let rpc::IbFabricsByIdsRequest { ib_fabric_ids } = request.into_inner();

    let max_find_by_ids = api.runtime_config.max_find_by_ids as usize;
    if ib_fabric_ids.len() > max_find_by_ids {
        return Err(CarbideError::InvalidArgument(format!(
            "no more than {max_find_by_ids} IDs can be accepted"
        ))
        .into());
    } else if ib_fabric_ids.is_empty() {
        return Err(
            CarbideError::InvalidArgument("at least one ID must be provided".to_string()).into(),
        );
    }

    let pkey_pools = &api.common_pools.infiniband.pkey_pools;
    let ib_fabrics = futures::future::try_join_all(ib_fabric_ids.into_iter().filter_map(|id| {
        let pool = pkey_pools.get(&id)?;
        Some(load_fabric(api, id, pool))
    }))
    .await?;

    Ok(Response::new(rpc::IbFabricList { ib_fabrics }))
}

pub(crate) async fn update(
    api: &Api,
    request: Request<rpc::IbFabricUpdateRequest>,
) -> Result<Response<rpc::IbFabric>, Status> {
    log_request_data(&request);

    let rpc::IbFabricUpdateRequest { id, config } = request.into_inner();

    let Some(pool) = api.common_pools.infiniband.pkey_pools.get(&id) else {
        return Err(CarbideError::NotFoundError {
            kind: "ib_fabric",
            id,
        }
        .into());
    };
    let config = config.ok_or(CarbideError::MissingArgument("config"))?;
    let requested = config
        .pkey_ranges
        .into_iter()
        .map(PkeyRange::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(CarbideError::from)?;
    let stored = stored_pkey_ranges(api.pg_pool(), pool).await?;
    let added_pkeys = added_pkeys(&requested, &stored).map_err(|error| match error {
        PkeyRangeError::Removed(_) | PkeyRangeError::ModeChanged(_) => {
            CarbideError::FailedPrecondition(error.to_string())
        }
        error => CarbideError::InvalidArgument(error.to_string()),
    })?;

    if !added_pkeys.is_empty() {
        reject_pkeys_in_ufm(api, &id, &added_pkeys).await?;

        // Growth inserts only the PKeys the pool lacks, so the whole requested
        // list is applied. It never removes a PKey, which keeps what the check
        // above saw in place when another update runs at the same time.
        let definition = ResourcePoolDef {
            pool_type: ResourcePoolType::Integer,
            ranges: requested.into_iter().map(Into::into).collect(),
            prefix: None,
            delegate_prefix_len: None,
        };
        api.resource_pool_registry
            .grow(
                &api.database_connection,
                &HashMap::from([(pool.name().to_owned(), definition)]),
            )
            .await
            .map_err(growth_error_status)?;
        tracing::info!(
            ib_fabric_id = %id,
            added_pkeys = added_pkeys.len(),
            "Added PKeys to InfiniBand fabric"
        );
    }

    Ok(Response::new(load_fabric(api, id, pool).await?))
}

/// `reject_pkeys_in_ufm` fails when UFM already reports a partition on a PKey
/// the update adds. NICo did not create that partition, so a partition
/// allocated on the PKey later would share it with ports NICo does not track.
async fn reject_pkeys_in_ufm(api: &Api, id: &str, added_pkeys: &[u16]) -> Result<(), CarbideError> {
    // The update can't be checked while UFM doesn't answer, so the caller
    // retries it.
    let unavailable = |error| match error {
        IbError::IBFabricError(message) => CarbideError::UnavailableError(format!(
            "failed to read the partitions of InfiniBand fabric {id} from UFM: {message}"
        )),
        error => CarbideError::from(error),
    };

    let partitions = api
        .ib_fabric_manager
        .new_client(id)
        .await
        .map_err(unavailable)?
        .get_ib_networks(GetPartitionOptions {
            include_guids_data: false,
            include_qos_conf: true,
        })
        .await
        .map_err(unavailable)?;

    match added_pkeys
        .iter()
        .find(|pkey| partitions.contains_key(*pkey))
    {
        Some(pkey) => Err(CarbideError::FailedPrecondition(format!(
            "PKey {pkey:#x} is already a partition in UFM and cannot be added"
        ))),
        None => Ok(()),
    }
}

/// `load_fabric` reports the PKey ranges and usage of a fabric from its PKey pool.
///
/// Both come from one snapshot, so a growth that commits between the two reads
/// can't make the ranges and the usage disagree.
async fn load_fabric(
    api: &Api,
    id: String,
    pool: &ResourcePool<u16>,
) -> Result<rpc::IbFabric, CarbideError> {
    let mut txn = api.txn_begin().await?;
    db::set_read_only_snapshot(&mut txn).await?;
    let pkey_ranges = stored_pkey_ranges(&mut txn, pool).await?;
    let pkey_stats = db::resource_pool::stats(&mut txn, pool.name()).await?;
    txn.commit().await?;

    Ok(rpc::IbFabric {
        id,
        config: Some(rpc::IbFabricConfig {
            pkey_ranges: pkey_ranges.into_iter().map(Into::into).collect(),
        }),
        status: Some(rpc::IbFabricStatus {
            pkey_stats: Some(pkey_stats.into()),
        }),
    })
}

/// `stored_pkey_ranges` reads the PKeys of a pool as ranges in ascending order.
async fn stored_pkey_ranges(
    conn: impl DbReader<'_>,
    pool: &ResourcePool<u16>,
) -> Result<Vec<PkeyRange>, CarbideError> {
    db::resource_pool::integer_ranges(conn, pool.name())
        .await?
        .into_iter()
        .map(PkeyRange::try_from)
        .collect::<Result<_, _>>()
        .map_err(|error| CarbideError::internal(error.to_string()))
}

pub(crate) async fn ufm_browse(
    api: &Api,
    request: Request<rpc::UfmBrowseRequest>,
) -> Result<tonic::Response<rpc::UfmBrowseResponse>, Status> {
    log_request_data(&request);

    let request = request.into_inner();

    let fabric = api
        .ib_fabric_manager
        .new_client(&request.fabric_id)
        .await
        .map_err(CarbideError::from)?;

    let response = fabric
        .raw_get(&request.path)
        .await
        .map_err(CarbideError::from)?;

    Ok(tonic::Response::new(::rpc::forge::UfmBrowseResponse {
        body: response.body,
        code: response.code.into(),
        headers: response
            .headers
            .into_iter()
            .map(|(k, v)| {
                (
                    k.map(|k| k.to_string()).unwrap_or_default(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
    }))
}
