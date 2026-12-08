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

use std::borrow::Cow;

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, patch, post};
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::state::bluefield::mode::Mode as DpuMode;
use crate::state::oem::OemState;
use crate::{Callbacks, http, redfish};

pub(in crate::redfish) fn resource(system_id: &str) -> redfish::Resource<'static> {
    redfish::Resource {
        odata_id: Cow::Owned(format!("/redfish/v1/Systems/{system_id}/Oem/Nvidia")),
        odata_type: Cow::Borrowed("#NvidiaComputerSystem.v1_0_0.NvidiaComputerSystem"),
        // Neither BF2 nor BF-3 provide Id & Name in the resource We
        // simulate this behavior by removing these fields from final answer.
        id: Cow::Borrowed(""),
        name: Cow::Borrowed(""),
    }
}

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    r.route(
        "/redfish/v1/Systems/{system_id}/Oem/Nvidia",
        get(get_oem_nvidia::<C>),
    )
    .route(
        // TODO: This is BF-3 only.
        "/redfish/v1/Systems/{system_id}/Oem/Nvidia/Actions/HostRshim.Set",
        post(hostrshim_set),
    )
    .route(
        // BF-3 OEM mode flip. Staged here and applied on the next power
        // cycle, the same as real hardware.
        "/redfish/v1/Systems/{system_id}/Oem/Nvidia/Actions/Mode.Set",
        post(mode_set::<C>),
    )
    .route(
        "/redfish/v1/Managers/{manager_id}/Oem/Nvidia",
        patch(patch_managers_oem_nvidia::<C>),
    )
}

async fn hostrshim_set() -> Response {
    json!({}).into_ok_response()
}

async fn get_oem_nvidia<C: Callbacks>(
    State(state): State<BmcState<C>>,
    axum::extract::Path(system_id): axum::extract::Path<String>,
) -> Response {
    let OemState::NvidiaBluefield(state) = state.oem_state else {
        return http::not_found();
    };
    use crate::redfish::schema::nvidia_computer_system::{Mode, NvidiaComputerSystem};
    let mut model = NvidiaComputerSystem::new();
    if let Some(mode) = state.mode() {
        model = model.mode(match mode {
            DpuMode::Nic => Mode::NicMode,
            DpuMode::Dpu => Mode::DpuMode,
        });
    }
    if let Some(base_mac) = state.base_mac() {
        let mut base_mac = base_mac.to_string();
        base_mac.retain(|character| character != ':');
        model = model.base_mac(base_mac);
    }
    // This complex OEM resource carries an URI but no Id or Name on BlueField.
    redfish::oem::object("#NvidiaComputerSystem.v1_0_0.NvidiaComputerSystem", model)
        .patch(json!({"@odata.id": resource(&system_id).odata_id}))
        .into_ok_response()
}

async fn patch_managers_oem_nvidia<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    if state.manager.find(&manager_id).is_none() {
        return http::not_found();
    }

    // This is used by enable_rshim_bmc() of libredfish client.
    json!({}).into_ok_response()
}

/// BF-3 OEM `Mode.Set`: queue a DPU/NIC mode flip. Like real hardware, the
/// change is staged and only takes effect on the next power cycle (applied in
/// `BmcState::on_event` on `PowerOn`), so a read-back before then still shows
/// the old mode.
async fn mode_set<C: Callbacks>(
    State(state): State<BmcState<C>>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let OemState::NvidiaBluefield(bluefield) = state.oem_state else {
        return http::not_found();
    };
    let Some(requested) = parse_requested_mode(&body) else {
        return http::bad_request("Mode.Set requires a `Mode` of `NicMode` or `DpuMode`");
    };
    bluefield.stage_mode(requested);
    // No response payload -- 204, per Redfish for an action with nothing to return.
    http::ok_no_content()
}

/// Parse the wire mode before passing it to the configured behavior.
fn parse_requested_mode(body: &serde_json::Value) -> Option<DpuMode> {
    match body.get("Mode").and_then(|mode| mode.as_str()) {
        Some(mode) if mode.eq_ignore_ascii_case("NicMode") => Some(DpuMode::Nic),
        Some(mode) if mode.eq_ignore_ascii_case("DpuMode") => Some(DpuMode::Dpu),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::test_support::{TestBmcConfig, create_test_bmc};
    use crate::{BmcEvent, DpuMachineInfo, DpuSettings, HardwareType, MachineInfo};

    #[test]
    fn parse_requested_mode_validates_strictly() {
        for (body, expected) in [
            (json!({ "Mode": "NicMode" }), Some(DpuMode::Nic)),
            (json!({ "Mode": "DpuMode" }), Some(DpuMode::Dpu)),
            (json!({ "Mode": "nicmode" }), Some(DpuMode::Nic)),
            (json!({}), None),
            (json!({ "Mode": "bogus" }), None),
        ] {
            assert_eq!(parse_requested_mode(&body), expected, "{body}");
        }
    }

    async fn get_json(router: &Router, path: &str) -> serde_json::Value {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn configured_mode_behavior_is_shared_by_redfish_and_power_on() {
        for (hardware, initial, applied) in [
            (
                HardwareType::DellPowerEdgeR750,
                Some("NicMode"),
                Some("DpuMode"),
            ),
            (HardwareType::DellPowerEdgeR760Bf4, None, None),
        ] {
            let info = {
                let mut pool = crate::test_support::TEST_MAC_POOL.lock().unwrap();
                MachineInfo::Dpu(DpuMachineInfo::new(
                    hardware,
                    &mut pool,
                    DpuSettings {
                        nic_mode: true,
                        ..Default::default()
                    },
                ))
            };
            let (router, state) = create_test_bmc(
                &info,
                TestBmcConfig::default(),
                "test-dpu".into(),
                false,
                Default::default(),
            );
            let system = state.system_state.primary_system_odata_id().unwrap();
            let path = format!("{system}/Oem/Nvidia");
            let before = get_json(&router, &path).await;
            assert_eq!(before.get("Mode").and_then(|v| v.as_str()), initial);
            let response = router
                .clone()
                .oneshot(
                    Request::post(format!("{path}/Actions/Mode.Set"))
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"Mode": "DpuMode"}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(get_json(&router, &path).await, before);
            state.on_event(&BmcEvent::BootCompleted);
            assert_eq!(state.bluefield_nic_mode(), Some(initial == Some("NicMode")));

            state.on_event(&BmcEvent::PowerOn);
            let after = get_json(&router, &path).await;
            assert_eq!(after.get("Mode").and_then(|v| v.as_str()), applied);
            assert_eq!(state.bluefield_nic_mode(), Some(false));
        }
    }
}
