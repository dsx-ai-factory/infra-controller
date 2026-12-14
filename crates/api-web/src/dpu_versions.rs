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

use std::sync::Arc;

use askama::Template;
use axum::Json;
use axum::extract::{Query, State as AxumState};
use axum::response::{Html, IntoResponse};
use carbide_api_core::Api;
use hyper::http::StatusCode;
use rpc::forge as forgerpc;

use super::pagination::{self, PageContext, PaginationParams};
use super::{Base, filters};
use crate::machine;

#[derive(Template)]
#[template(path = "dpu_versions.html")]
struct DpuVersions {
    machines: Vec<Row>,
    page: PageContext,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
struct Row {
    // Kept first so derived `Ord` sorts rows by DPU machine ID before pagination.
    dpu_machine_id: String,
    host_machine_id: String,
    state: String,
    dpu_type: String,
    dpu_agent_version: String,
    firmware_version: String,
    bmc_version: String,
    bios_version: String,
    hbn_version: String,
}

impl From<forgerpc::Machine> for Row {
    fn from(machine: forgerpc::Machine) -> Self {
        let state = match machine.state.split_once(' ') {
            Some((state, _)) => state.to_owned(),
            None => machine.state,
        };
        let status = machine.status.unwrap_or_default();

        Row {
            dpu_machine_id: machine.id.map(|id| id.to_string()).unwrap_or_default(),
            host_machine_id: status
                .associated_host_machine_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
            dpu_type: status
                .discovery_info
                .as_ref()
                .and_then(|di| di.dmi_data.as_ref())
                .map(|dmi_data| dmi_data.product_name.clone())
                .unwrap_or_default(),
            state,
            dpu_agent_version: machine
                .inventory
                .as_ref()
                .and_then(|inventory| {
                    inventory
                        .components
                        .iter()
                        .find(|c| c.name == "carbide-dpu-agent" || c.name == "forge-dpu-agent")
                        .map(|c| c.version.clone())
                })
                .unwrap_or_default(),
            firmware_version: status
                .discovery_info
                .as_ref()
                .and_then(|di| di.dpu_info.as_ref())
                .map(|dpu| dpu.firmware_version.clone())
                .unwrap_or_default(),
            bmc_version: status
                .bmc_status
                .as_ref()
                .and_then(|bmc| bmc.firmware_version.clone())
                .unwrap_or_default(),
            bios_version: status
                .discovery_info
                .as_ref()
                .and_then(|di| di.dmi_data.as_ref())
                .map(|dmi_data| dmi_data.bios_version.clone())
                .unwrap_or_default(),
            hbn_version: machine
                .inventory
                .and_then(|inv| {
                    inv.components
                        .iter()
                        .find(|c| c.name.contains("hbn"))
                        .map(|c| c.version.clone())
                })
                .unwrap_or_default(),
        }
    }
}

async fn fetch_dpus(api: &Arc<Api>) -> Result<Vec<Row>, tonic::Status> {
    let machines = machine::fetch_machines(
        api.clone(),
        forgerpc::MachineSearchConfig {
            include_dpus: true,
            exclude_hosts: true,
            ..Default::default()
        },
    )
    .await?;

    let mut rows: Vec<Row> = machines.machines.into_iter().map(Row::from).collect();
    rows.sort_unstable();

    Ok(rows)
}

pub(super) async fn list_html(
    AxumState(state): AxumState<Arc<Api>>,
    Query(params): Query<PaginationParams>,
) -> impl IntoResponse {
    let machines = match fetch_dpus(&state).await {
        Ok(m) => m,
        Err(err) => {
            tracing::error!(error = %err, "fetch_dpus");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Error loading DPUs").into_response();
        }
    };

    let (info, machines) = pagination::paginate_vec(machines, &params);

    let tmpl = DpuVersions {
        machines,
        page: PageContext::new(info, "/admin/dpu/versions"),
    };
    (StatusCode::OK, Html(tmpl.render().unwrap())).into_response()
}

pub(super) async fn list_json(AxumState(state): AxumState<Arc<Api>>) -> impl IntoResponse {
    let machines = match fetch_dpus(&state).await {
        Ok(m) => m,
        Err(err) => {
            tracing::error!(error = %err, "fetch_dpus");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Error loading DPUs").into_response();
        }
    };
    (StatusCode::OK, Json(machines)).into_response()
}

impl super::Base for DpuVersions {}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    const DPU_FIRST: &str = "fm100dsasb5dsh6e6ogogslpovne4rj82rp9jlf00qd7mcvmaadv85phk3g";
    const DPU_MIDDLE: &str = "fm100dt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";
    const DPU_LAST: &str = "fm100dtjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0";
    const HOST_EARLIER: &str = "fm100hsasb5dsh6e6ogogslpovne4rj82rp9jlf00qd7mcvmaadv85phk3g";
    const HOST_LATER: &str = "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0";

    fn dpu_machine(id: &str, host_id: Option<&str>) -> forgerpc::Machine {
        forgerpc::Machine {
            id: Some(id.parse().unwrap()),
            status: Some(forgerpc::MachineStatus {
                associated_host_machine_id: host_id.map(|h| h.parse().unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn row_ord_sorts_by_dpu_machine_id() {
        let expected = vec![
            (DPU_FIRST.to_string(), HOST_LATER.to_string()),
            (DPU_MIDDLE.to_string(), String::new()),
            (DPU_LAST.to_string(), HOST_EARLIER.to_string()),
        ];

        value_scenarios!(run = |machines: Vec<forgerpc::Machine>| {
            let mut rows: Vec<Row> = machines.into_iter().map(Row::from).collect();
            rows.sort_unstable();
            rows.into_iter()
                .map(|row| (row.dpu_machine_id, row.host_machine_id))
                .collect::<Vec<_>>()
        };
            "permutations and inverse host IDs sort strictly by dpu_machine_id" {
                vec![
                    dpu_machine(DPU_LAST, Some(HOST_EARLIER)),
                    dpu_machine(DPU_FIRST, Some(HOST_LATER)),
                    dpu_machine(DPU_MIDDLE, None),
                ] => expected.clone(),
                vec![
                    dpu_machine(DPU_MIDDLE, None),
                    dpu_machine(DPU_LAST, Some(HOST_EARLIER)),
                    dpu_machine(DPU_FIRST, Some(HOST_LATER)),
                ] => expected,
            }
        );
    }
}
