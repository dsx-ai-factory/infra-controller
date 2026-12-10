/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Standard Redfish firmware operations.

use std::sync::Arc;

use async_trait::async_trait;
use bmc_platform::{
    DriverOutcome, Firmware, FirmwareComponent, FirmwareUpload, ImageUpdate, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;
use nv_redfish::schema::software_inventory::SoftwareInventory;
use nv_redfish::update_service::MultipartUpdateParameters;

use crate::firmware::support::RedfishFirmwareExt as _;

/// Standard Redfish inventory, SimpleUpdate, and multipart upload.
pub(crate) struct StandardFirmware;

#[async_trait]
impl<B: Bmc> Firmware<B> for StandardFirmware {
    fn standard(&self) -> &dyn Firmware<B> {
        self
    }

    async fn inventory(
        &self,
        cx: &OpCx<'_, B>,
    ) -> Result<Vec<Arc<SoftwareInventory>>, PlatformError> {
        let inventories = cx
            .update_service()
            .await?
            .firmware_inventories()
            .await
            .map_err(|error| cx.map_redfish_error(error))?
            .ok_or(PlatformError::Unsupported)?;
        Ok(inventories
            .into_iter()
            .map(|inventory| inventory.raw())
            .collect())
    }

    /// Uploads through the advertised `MultipartHttpPushUri` with empty
    /// parameters, leaving the target to the image.
    async fn multipart_update(
        &self,
        cx: &OpCx<'_, B>,
        upload: FirmwareUpload,
    ) -> Result<DriverOutcome, PlatformError> {
        let service = cx.multipart_update_service().await?;
        cx.multipart_upload(
            &service,
            upload,
            &MultipartUpdateParameters::default(),
            Vec::new(),
        )
        .await
    }

    /// Runs the advertised `UpdateService.SimpleUpdate` action, leaving the
    /// target and transfer protocol to the image and its URI.
    async fn simple_update(
        &self,
        cx: &OpCx<'_, B>,
        update: &ImageUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        if update.component != FirmwareComponent::Unknown {
            return Err(PlatformError::Unsupported);
        }
        cx.simple_update_action(&update.image_uri, None, None).await
    }
}
