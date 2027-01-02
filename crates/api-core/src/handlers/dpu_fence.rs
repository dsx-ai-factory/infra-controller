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
//! Recording a DPU as fenced: powered off or cut off from its uplinks, so it renders nothing
//! anymore. Core stops waiting for it on address holds and released links and slots. NICo
//! programs no switch, so the fence rests on the operator's statement.

use ::rpc::forge as rpc;
use carbide_uuid::machine::DpuMachineId;
use chrono::{SecondsFormat, Utc};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::gw_slot;
use crate::handlers::utils::convert_and_log_machine_id;

pub(crate) async fn mark_dpu_fenced(
    api: &Api,
    request: Request<rpc::MarkDpuFencedRequest>,
) -> Result<Response<rpc::MarkDpuFencedResponse>, Status> {
    log_request_data(&request);
    let request = request.into_inner();
    let dpu_machine_id: DpuMachineId = convert_and_log_machine_id(request.dpu_machine_id.as_ref())?;

    // A configured GW DPU gets GW rows with every config it fetches, so a fence would not hold.
    if gw_slot::find_gw_dpu(&api.runtime_config, &dpu_machine_id).is_some() {
        return Err(CarbideError::FailedPrecondition(format!(
            "DPU {dpu_machine_id} is listed in gw_dpus; remove it from the site configuration \
             before fencing it"
        ))
        .into());
    }

    let mut txn = api.txn_begin().await?;
    let released = match db::dpu_gw_config::lock_reported_at(&mut txn, &dpu_machine_id).await? {
        // A DPU that never fetched a GW config renders nothing and is on no hold.
        None => Vec::new(),
        Some(reported_at) => {
            if let Some(reported_at) = reported_at {
                let age = Utc::now()
                    .signed_duration_since(reported_at)
                    .to_std()
                    .unwrap_or_default();
                if age <= api.runtime_config.gw_report_stale_after {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "DPU {dpu_machine_id} reported at {}; a fenced DPU is powered off or cut \
                         off from its uplinks",
                        reported_at.to_rfc3339_opts(SecondsFormat::Secs, true)
                    ))
                    .into());
                }
            }
            db::dpu_gw_config::record_fenced(&mut txn, &dpu_machine_id).await?;
            db::tray_internet_link::remove_released(&mut txn, &dpu_machine_id, None).await?;
            db::gw_slot::remove_released(&mut txn, &dpu_machine_id, None).await?;
            db::public_address_hold::leave(&mut txn, &dpu_machine_id, None).await?
        }
    };
    let public_ips = db::public_ip::find_ids_by_vpc_addresses(&mut txn, &released).await?;
    txn.commit().await?;
    crate::public_ip_controller::wake(&api.database_connection, public_ips).await;

    Ok(Response::new(rpc::MarkDpuFencedResponse {}))
}
