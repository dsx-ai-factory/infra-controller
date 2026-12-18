/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Firmware mechanics shared by several vendor drivers.

use std::pin::Pin;
use std::sync::Arc;

use bmc_platform::{DriverOutcome, FirmwareUpload, OpCx, OperationReference, PlatformError};
use nv_redfish::core::upload::HttpPushUriUpdateRequest;
use nv_redfish::core::{
    Action, Bmc, EdmDateTimeOffset, EntityTypeRef, ModificationResponse, MultipartUpdateRequest,
    ODataId, OemMultipartPart, Repair, RepairError, UploadReader, UploadStream,
};
use nv_redfish::schema::message::Message;
use nv_redfish::schema::software_inventory::SoftwareInventory;
use nv_redfish::schema::update_service::{TransferProtocolType, UpdateServiceSimpleUpdateAction};
use nv_redfish::update_service::UpdateService;
use serde::{Deserialize, Serialize};

use crate::resources::RedfishResourcesExt as _;

/// Firmware discovery and upload mechanics shared by firmware drivers.
pub(super) trait RedfishFirmwareExt<B: Bmc> {
    /// The `@odata.id` of each firmware inventory entry in `ids`, for update
    /// targets; `Unsupported` when the BMC lists one of them under no such id.
    async fn firmware_inventory_targets(&self, ids: &[&str]) -> Result<Vec<String>, PlatformError>;

    /// The `@odata.id` of the chassis `id`, for update targets.
    async fn firmware_chassis_target(&self, id: &str) -> Result<String, PlatformError>;

    /// The firmware inventory entry at `member`, with the platform's repairs
    /// and then `repair` applied before it is decoded. A `ReleaseDate` that is
    /// not a `DateTimeOffset` reads as absent.
    async fn firmware_inventory_member<R: Repair>(
        &self,
        member: &str,
        repair: &R,
    ) -> Result<Arc<SoftwareInventory>, PlatformError>;

    /// The service root's update service.
    async fn update_service(&self) -> Result<UpdateService<B>, PlatformError>;

    /// The update service, `Unsupported` unless it advertises a non-empty
    /// `MultipartHttpPushUri`. Read it before changing anything the upload
    /// depends on, so a BMC without multipart push is left as it was.
    async fn multipart_update_service(&self) -> Result<UpdateService<B>, PlatformError>;

    /// The update service, `Unsupported` unless it advertises a non-empty
    /// `HttpPushUri`.
    async fn http_push_update_service(&self) -> Result<UpdateService<B>, PlatformError>;

    /// Uploads `upload` with `parameters` and any OEM parts to the
    /// `MultipartHttpPushUri` of `service`, from
    /// [`Self::multipart_update_service`]; a 404 means the BMC does not
    /// implement multipart push.
    async fn multipart_upload<V>(
        &self,
        service: &UpdateService<B>,
        upload: FirmwareUpload,
        parameters: &V,
        oem_parts: Vec<OemMultipartPart>,
    ) -> Result<DriverOutcome, PlatformError>
    where
        V: Serialize + Send + Sync;

    /// Has the BMC fetch `image_uri` over `transfer_protocol` onto `targets`
    /// through the advertised `UpdateService.SimpleUpdate` action.
    async fn simple_update_action(
        &self,
        image_uri: &str,
        transfer_protocol: Option<TransferProtocolType>,
        targets: Option<Vec<String>>,
    ) -> Result<DriverOutcome, PlatformError>;

    /// Uploads the raw image of `upload` to the `HttpPushUri` of `service`,
    /// from [`Self::http_push_update_service`]; a 404 means the BMC does not
    /// implement it.
    async fn http_push_upload(
        &self,
        service: &UpdateService<B>,
        upload: FirmwareUpload,
    ) -> Result<DriverOutcome, PlatformError>;
}

impl<B: Bmc> RedfishFirmwareExt<B> for OpCx<'_, B> {
    async fn firmware_inventory_targets(&self, ids: &[&str]) -> Result<Vec<String>, PlatformError> {
        let inventories = self
            .update_service()
            .await?
            .firmware_inventories()
            .await
            .map_err(|error| self.map_redfish_error(error))?
            .ok_or(PlatformError::Unsupported)?;
        ids.iter()
            .map(|id| {
                inventories
                    .iter()
                    .map(|inventory| inventory.raw())
                    .find(|inventory| inventory.id == *id)
                    .map(|inventory| inventory.odata_id().to_string())
                    .ok_or(PlatformError::Unsupported)
            })
            .collect()
    }

    async fn firmware_chassis_target(&self, id: &str) -> Result<String, PlatformError> {
        self.chassis_by_id(id)
            .await?
            .map(|chassis| chassis.raw().odata_id().to_string())
            .ok_or(PlatformError::Unsupported)
    }

    async fn firmware_inventory_member<R: Repair>(
        &self,
        member: &str,
        repair: &R,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        self.service_root()
            .compat()
            .get_repaired(&ODataId::from(member.to_string()), &MemberRepair(repair))
            .await
            .map_err(|error| match error {
                RepairError::Transport(error) => self.map_redfish_error(error.into()),
                RepairError::Decode(error) => PlatformError::InvalidResponse {
                    message: format!("firmware inventory {member}: {error}"),
                },
            })
    }

    async fn update_service(&self) -> Result<UpdateService<B>, PlatformError> {
        self.service_root()
            .update_service()
            .await
            .map_err(|error| self.map_redfish_error(error))?
            .ok_or(PlatformError::Unsupported)
    }

    async fn multipart_update_service(&self) -> Result<UpdateService<B>, PlatformError> {
        let service = self.update_service().await?;
        match service.raw().multipart_http_push_uri.as_deref() {
            Some(uri) if !uri.trim().is_empty() => Ok(service),
            _ => Err(PlatformError::Unsupported),
        }
    }

    async fn http_push_update_service(&self) -> Result<UpdateService<B>, PlatformError> {
        let service = self.update_service().await?;
        match service.raw().http_push_uri.as_deref() {
            Some(uri) if !uri.trim().is_empty() => Ok(service),
            _ => Err(PlatformError::Unsupported),
        }
    }

    async fn multipart_upload<V>(
        &self,
        service: &UpdateService<B>,
        upload: FirmwareUpload,
        parameters: &V,
        oem_parts: Vec<OemMultipartPart>,
    ) -> Result<DriverOutcome, PlatformError>
    where
        V: Serialize + Send + Sync,
    {
        let request: MultipartUpdateRequest<'_, Pin<Box<dyn UploadReader>>, V> =
            MultipartUpdateRequest {
                update_parameters: parameters,
                update_stream: upload.image,
                oem_parts,
                upload_timeout: upload.timeout,
            };
        upload_result(self, service.multipart_update(request).await)
    }

    async fn http_push_upload(
        &self,
        service: &UpdateService<B>,
        upload: FirmwareUpload,
    ) -> Result<DriverOutcome, PlatformError> {
        let request: HttpPushUriUpdateRequest<Pin<Box<dyn UploadReader>>> =
            HttpPushUriUpdateRequest {
                update_stream: UploadStream {
                    reader: upload.image.reader,
                    content_length: upload.image.content_length,
                },
                upload_timeout: upload.timeout,
            };
        upload_result(self, service.http_push_uri_update(request).await)
    }

    async fn simple_update_action(
        &self,
        image_uri: &str,
        transfer_protocol: Option<TransferProtocolType>,
        targets: Option<Vec<String>>,
    ) -> Result<DriverOutcome, PlatformError> {
        let service = self.update_service().await?.raw();
        let action = service
            .actions
            .as_ref()
            .and_then(|actions| actions.simple_update.as_ref())
            .ok_or(PlatformError::Unsupported)?;
        let request = UpdateServiceSimpleUpdateAction {
            redfish_annotations: Default::default(),
            image_uri: image_uri.to_string(),
            transfer_protocol,
            targets,
            username: None,
            password: None,
            force_update: None,
            stage: None,
            local_image: None,
            exclude_targets: None,
        };
        let action = Action::<_, UpdateResponse>::new(action.target.clone());
        self.action_response(&action, &request)
            .await
            .map(update_outcome)
    }
}

/// Rewrites a firmware inventory entry's `Version` with the function it
/// holds. The rewrite happens before decoding because `SoftwareInventory` is
/// not `Clone`, so a driver cannot change a decoded entry it shares.
pub(super) struct VersionRepair(pub(super) fn(&str) -> &str);

impl Repair for VersionRepair {
    fn repair(&self, document: &mut serde_json::Value) {
        if let Some(serde_json::Value::String(version)) = document.get_mut("Version") {
            *version = (self.0)(version).to_string();
        }
    }
}

/// Applies a driver's repair, then drops a `ReleaseDate` that is not a
/// `DateTimeOffset`. nv-redfish repairs only Dell's placeholders, and any
/// other unparseable date would fail the whole entry.
struct MemberRepair<'a, R>(&'a R);

impl<R: Repair> Repair for MemberRepair<'_, R> {
    fn repair(&self, document: &mut serde_json::Value) {
        self.0.repair(document);
        if let Some(entry) = document.as_object_mut()
            && let Some(serde_json::Value::String(date)) = entry.get("ReleaseDate")
            && date.parse::<EdmDateTimeOffset>().is_err()
        {
            entry.remove("ReleaseDate");
        }
    }
}

/// The work an upload request started; a 404 means the BMC does not
/// implement the upload URI.
fn upload_result<B: Bmc>(
    cx: &OpCx<'_, B>,
    response: Result<ModificationResponse<UpdateResponse>, nv_redfish::Error<B>>,
) -> Result<DriverOutcome, PlatformError> {
    response
        .map(update_outcome)
        .map_err(|error| match cx.map_redfish_error(error) {
            PlatformError::Bmc { status: 404, .. } => PlatformError::Unsupported,
            other => other,
        })
}

/// The message announcing the task an update started.
const TASK_STARTED: &str = "Task.1.0.New";

/// An upload or `SimpleUpdate` answered without `202 Accepted`: the started
/// task is announced in `Messages`, or the body is the task itself, which
/// names its type or reports its state. A body carrying an `error` is not
/// one, so nv-redfish still reports the BMC's error.
#[derive(Deserialize)]
#[serde(try_from = "UpdateResponseBody")]
pub(super) struct UpdateResponse {
    odata_id: Option<ODataId>,
    odata_type: Option<String>,
    task_state: Option<serde_json::Value>,
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct UpdateResponseBody {
    #[serde(rename = "@odata.id")]
    odata_id: Option<ODataId>,
    #[serde(rename = "@odata.type")]
    odata_type: Option<String>,
    #[serde(rename = "TaskState")]
    task_state: Option<serde_json::Value>,
    #[serde(rename = "Messages", default)]
    messages: Vec<Message>,
    error: Option<serde_json::Value>,
}

impl TryFrom<UpdateResponseBody> for UpdateResponse {
    type Error = &'static str;

    fn try_from(body: UpdateResponseBody) -> Result<Self, Self::Error> {
        if body.error.is_some() {
            return Err("an error response is not an update response");
        }
        Ok(Self {
            odata_id: body.odata_id,
            odata_type: body.odata_type,
            task_state: body.task_state,
            messages: body.messages,
        })
    }
}

/// The task an update started, or completion when it started none.
pub(super) fn update_outcome(response: ModificationResponse<UpdateResponse>) -> DriverOutcome {
    let ModificationResponse::Entity(body) = response else {
        return DriverOutcome::from(response);
    };
    let announced = body.messages.iter().find_map(|message| {
        (message.message_id == TASK_STARTED)
            .then(|| message.message_args.as_ref()?.first().cloned())
            .flatten()
    });
    let task = body
        .odata_type
        .as_deref()
        .is_some_and(|odata_type| odata_type.starts_with("#Task."))
        || body.task_state.is_some();
    match announced
        .map(ODataId::from)
        .or(body.odata_id.filter(|_| task))
    {
        Some(uri) => DriverOutcome::accepted(OperationReference::RedfishTask {
            uri,
            retry_after_seconds: None,
            task: None,
        }),
        None => DriverOutcome::complete(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_upload_answered_with_a_task_message_is_tracked_as_that_task() {
        let entity = |body| {
            ModificationResponse::Entity(
                serde_json::from_value::<UpdateResponse>(body).expect("upload response"),
            )
        };
        assert_eq!(
            update_outcome(entity(json!({"Messages": [{
                "MessageId": TASK_STARTED,
                "MessageArgs": ["/redfish/v1/TaskService/Tasks/3"],
            }]}))),
            DriverOutcome::accepted(OperationReference::RedfishTask {
                uri: "/redfish/v1/TaskService/Tasks/3".to_string().into(),
                retry_after_seconds: None,
                task: None,
            })
        );
        assert_eq!(
            update_outcome(entity(json!({"Messages": []}))),
            DriverOutcome::complete()
        );
    }

    #[test]
    fn an_upload_answered_with_the_task_itself_is_tracked_as_that_task() {
        let entity = |body| {
            ModificationResponse::Entity(
                serde_json::from_value::<UpdateResponse>(body).expect("upload response"),
            )
        };
        let task_5 = DriverOutcome::accepted(OperationReference::RedfishTask {
            uri: "/redfish/v1/TaskService/Tasks/5".to_string().into(),
            retry_after_seconds: None,
            task: None,
        });
        for (scenario, body) in [
            (
                "names its type",
                json!({"@odata.id": "/redfish/v1/TaskService/Tasks/5", "@odata.type": "#Task.v1_4_3.Task"}),
            ),
            (
                "reports its state without a type",
                json!({"@odata.id": "/redfish/v1/TaskService/Tasks/5", "TaskState": "Running"}),
            ),
        ] {
            assert_eq!(update_outcome(entity(body)), task_5, "{scenario}");
        }
        assert_eq!(
            update_outcome(entity(json!({"@odata.id": "/redfish/v1/UpdateService"}))),
            DriverOutcome::complete(),
            "another resource"
        );
    }

    #[test]
    fn an_error_body_is_not_an_update_response() {
        let error = json!({"error": {
            "code": "Base.1.0.GeneralError",
            "message": "image rejected",
        }});
        assert!(serde_json::from_value::<UpdateResponse>(error).is_err());
    }
}
