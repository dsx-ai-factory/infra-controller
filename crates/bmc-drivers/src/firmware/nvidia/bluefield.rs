/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{DriverOutcome, Firmware, FirmwareComponent, ImageUpdate, OpCx, PlatformError};
use nv_redfish::core::Bmc;
use nv_redfish::schema::update_service::TransferProtocolType;

use crate::firmware::standard::StandardFirmware;
use crate::firmware::support::RedfishFirmwareExt as _;

/// The firmware inventory entry a DPU OS image installs onto, spelled as
/// BlueField BMCs have always been sent it.
const DPU_OS_TARGET: &str = "redfish/v1/UpdateService/FirmwareInventory/DPU_OS";

/// NVIDIA BlueField DPU BMCs: a DPU OS (BFB) image is fetched over HTTP onto
/// the `DPU_OS` inventory entry.
pub(crate) struct BlueFieldFirmware;

#[async_trait]
impl<B: Bmc> Firmware<B> for BlueFieldFirmware {
    fn standard(&self) -> &dyn Firmware<B> {
        &StandardFirmware
    }

    async fn simple_update(
        &self,
        cx: &OpCx<'_, B>,
        update: &ImageUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        if update.component != FirmwareComponent::DpuOs {
            return self.standard().simple_update(cx, update).await;
        }
        cx.simple_update_action(
            &update.image_uri,
            Some(TransferProtocolType::Http),
            Some(vec![DPU_OS_TARGET.to_string()]),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use bmc_platform::OperationReference;
    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, body, path};

    const UPDATE_SERVICE: &str = "/redfish/v1/UpdateService";
    const SIMPLE_UPDATE: &str = "/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate";
    const IMAGE: &str = "http://images.invalid/forge.bfb";

    fn bluefield() -> Fixture {
        Fixture::new("Nvidia", "BlueField-3 DPU", "Bluefield", "Bluefield_BMC").document(
            UPDATE_SERVICE,
            json!({
                "@odata.id": UPDATE_SERVICE,
                "Id": "UpdateService",
                "Name": "Update Service",
                "Actions": {"#UpdateService.SimpleUpdate": {"target": SIMPLE_UPDATE}},
            }),
        )
    }

    fn dpu_os() -> ImageUpdate {
        ImageUpdate {
            image_uri: IMAGE.to_string(),
            component: FirmwareComponent::DpuOs,
        }
    }

    #[tokio::test]
    async fn images_are_fetched_through_simple_update() {
        let cases = [
            (
                "a DPU OS image onto DPU_OS over HTTP",
                FirmwareComponent::DpuOs,
                Some(json!({
                    "ImageURI": IMAGE,
                    "TransferProtocol": "HTTP",
                    "Targets": [DPU_OS_TARGET],
                })),
            ),
            (
                "an image that names its own target",
                FirmwareComponent::Unknown,
                Some(json!({"ImageURI": IMAGE})),
            ),
            ("a component it cannot target", FirmwareComponent::Bmc, None),
        ];
        for (scenario, component, expected) in cases {
            let bmc = bluefield().build().await;
            let cx = bmc.cx().await;

            let outcome = BlueFieldFirmware
                .simple_update(
                    &cx,
                    &ImageUpdate {
                        image_uri: IMAGE.to_string(),
                        component,
                    },
                )
                .await;

            let writes: Vec<_> = bmc
                .writes()
                .iter()
                .map(|write| (path(write).to_string(), body(write)))
                .collect();
            match expected {
                Some(request) => {
                    assert!(outcome.is_ok(), "{scenario}: {outcome:?}");
                    assert_eq!(writes, [(SIMPLE_UPDATE.to_string(), request)], "{scenario}");
                }
                None => {
                    assert_eq!(outcome, Err(PlatformError::Unsupported), "{scenario}");
                    assert!(writes.is_empty(), "{scenario}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_simple_update_answered_with_its_task_is_tracked_as_that_task() {
        let task = "/redfish/v1/TaskService/Tasks/0";
        let bmc = bluefield()
            .respond(
                Method::POST,
                SIMPLE_UPDATE,
                StatusCode::OK,
                Some(json!({
                    "@odata.id": task,
                    "@odata.type": "#Task.v1_4_3.Task",
                    "Id": "0",
                    "Name": "Task 0",
                    "TaskState": "Running",
                })),
            )
            .build()
            .await;
        let cx = bmc.cx().await;

        let outcome = BlueFieldFirmware.simple_update(&cx, &dpu_os()).await;

        assert_eq!(
            outcome,
            Ok(DriverOutcome::accepted(OperationReference::RedfishTask {
                uri: task.to_string().into(),
                retry_after_seconds: None,
                task: None,
            }))
        );
    }
}
