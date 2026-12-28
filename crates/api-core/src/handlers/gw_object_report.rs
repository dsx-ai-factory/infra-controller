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

//! What a DPU reports about the GW objects it renders.

use ::rpc::forge as rpc;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::public_ip::PublicIpId;
use model::gw_object::{GwObjectKind, GwObjectReport};
use sqlx::PgConnection;

use crate::CarbideError;

/// Stores the GW object statuses of a DPU's network status report and returns the public IPs
/// whose stored status changed.
///
/// A report is stored only when the DPU applied the GW config version Core last sent it. Core
/// settles that version when the agent fetches its config and the agent reports after applying
/// what it fetched, so a report against that version describes the rows Core sent. A status for
/// an object the DPU does not render is stored with the rest and never read: the controller reads
/// only the reports of the DPUs it expects to render each object.
pub(super) async fn record(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    status: &rpc::DpuNetworkStatus,
) -> Result<Vec<PublicIpId>, CarbideError> {
    let Some(applied) = status.applied_gw_config_version else {
        return Ok(Vec::new());
    };
    // Core never sends a version this large. The rest of the network status still counts.
    let Ok(applied) = i64::try_from(applied) else {
        tracing::warn!(%dpu_machine_id, applied, "ignoring an applied GW config version Core never sent");
        return Ok(Vec::new());
    };
    if !db::dpu_gw_config::record_applied(txn, dpu_machine_id, applied).await? {
        return Ok(Vec::new());
    }
    let mut reports = Vec::with_capacity(status.gw_objects.len());
    for object in &status.gw_objects {
        // A newer agent may report kinds this Core does not know.
        if object.kind() == rpc::GwObjectKind::Unspecified {
            continue;
        }
        match GwObjectReport::try_from(object) {
            Ok(report) => reports.push(report),
            Err(error) => {
                tracing::warn!(%dpu_machine_id, %error, "ignoring a GW object status");
            }
        }
    }
    let changed = db::gw_object_report::replace_for_dpu(txn, dpu_machine_id, &reports).await?;
    Ok(changed
        .into_iter()
        .filter(|(kind, _)| *kind == GwObjectKind::PublicIp)
        .map(|(_, id)| PublicIpId::from(id))
        .collect())
}
