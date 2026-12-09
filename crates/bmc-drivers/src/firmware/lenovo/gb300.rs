/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    DriverOutcome, Firmware, FirmwareComponent, FirmwareUpload, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;

use crate::firmware::standard::StandardFirmware;
use crate::firmware::support::RedfishFirmwareExt as _;

/// Lenovo GB300 AMI: a BMC image, or one that names its own target, goes to
/// the `HttpPushUri`, the only update path verified on this platform, even
/// where `MultipartHttpPushUri` is also advertised. The push carries no
/// target, so other images are unsupported.
pub(crate) struct Gb300Firmware;

#[async_trait]
impl<B: Bmc> Firmware<B> for Gb300Firmware {
    fn standard(&self) -> &dyn Firmware<B> {
        &StandardFirmware
    }

    async fn multipart_update(
        &self,
        cx: &OpCx<'_, B>,
        upload: FirmwareUpload,
    ) -> Result<DriverOutcome, PlatformError> {
        if !matches!(
            upload.component,
            FirmwareComponent::Bmc | FirmwareComponent::Unknown
        ) {
            return Err(PlatformError::Unsupported);
        }
        let service = cx.http_push_update_service().await?;
        cx.http_push_upload(&service, upload).await
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::time::Duration;

    use axum::http::{Method, StatusCode};
    use bmc_platform::OperationReference;
    use nv_redfish::core::{DataStream, UploadReader};
    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, path};

    const UPDATE_SERVICE: &str = "/redfish/v1/UpdateService";
    const IMAGE: &[u8] = b"bmc image";

    fn fixture(update_service: serde_json::Value) -> Fixture {
        Fixture::new("AMI", "AMI Redfish Server", "System_0", "Self")
            .document(UPDATE_SERVICE, update_service)
            .respond(
                Method::POST,
                UPDATE_SERVICE,
                StatusCode::OK,
                Some(json!({
                    "@odata.id": "/redfish/v1/TaskService/Tasks/7",
                    "@odata.type": "#Task.v1_4_3.Task",
                    "Id": "7",
                    "Name": "Task",
                })),
            )
    }

    fn upload(component: FirmwareComponent) -> FirmwareUpload {
        let reader: Pin<Box<dyn UploadReader>> = Box::pin(futures::io::Cursor::new(IMAGE));
        FirmwareUpload {
            image: DataStream::new("image.fwpkg", reader),
            component,
            apply_immediately: true,
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn untargeted_images_are_pushed_raw_to_the_http_push_uri() {
        for (scenario, component) in [
            ("a BMC image", FirmwareComponent::Bmc),
            (
                "an image that names its own target",
                FirmwareComponent::Unknown,
            ),
        ] {
            let bmc = fixture(json!({
                "@odata.id": UPDATE_SERVICE,
                "Id": "UpdateService",
                "Name": "Update Service",
                "HttpPushUri": UPDATE_SERVICE,
                "MultipartHttpPushUri": "/redfish/v1/UpdateService/upload",
            }))
            .build()
            .await;
            let cx = bmc.cx().await;

            let outcome = Gb300Firmware.multipart_update(&cx, upload(component)).await;

            assert_eq!(
                outcome,
                Ok(DriverOutcome::accepted(OperationReference::RedfishTask {
                    uri: "/redfish/v1/TaskService/Tasks/7".to_string().into(),
                    retry_after_seconds: None,
                    task: None,
                })),
                "{scenario}"
            );
            let writes = bmc.writes();
            let pushed: Vec<_> = writes
                .iter()
                .map(|request| (path(request), request.body.as_slice()))
                .collect();
            assert_eq!(pushed, [(UPDATE_SERVICE, IMAGE)], "{scenario}");
        }
    }

    #[tokio::test]
    async fn other_uploads_are_refused_without_writes() {
        for (scenario, push_uri, component) in [
            (
                "a BMC image without an HttpPushUri",
                None,
                FirmwareComponent::Bmc,
            ),
            (
                "a UEFI image",
                Some(UPDATE_SERVICE),
                FirmwareComponent::Uefi,
            ),
        ] {
            let mut service = json!({
                "@odata.id": UPDATE_SERVICE,
                "Id": "UpdateService",
                "Name": "Update Service",
                "MultipartHttpPushUri": "/redfish/v1/UpdateService/upload",
            });
            if let Some(push_uri) = push_uri {
                service["HttpPushUri"] = json!(push_uri);
            }
            let bmc = fixture(service).build().await;
            let cx = bmc.cx().await;

            let outcome = Gb300Firmware.multipart_update(&cx, upload(component)).await;

            assert_eq!(outcome, Err(PlatformError::Unsupported), "{scenario}");
            assert!(bmc.writes().is_empty(), "{scenario}");
        }
    }
}
