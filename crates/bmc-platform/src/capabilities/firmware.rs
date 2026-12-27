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

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nv_redfish::core::{Bmc, DataStream, UploadReader};
use nv_redfish::schema::software_inventory::SoftwareInventory;
use serde_json::Value;
use tokio::fs::File;
use tokio_util::compat::TokioAsyncReadCompatExt as _;

use crate::{DriverOutcome, OpCx, PlatformError};

/// The device a firmware image updates; each driver turns it into the targets
/// and OEM parameters its BMC needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FirmwareComponent {
    Bmc,
    Uefi,
    ErotBmc,
    ErotBios,
    CpldMid,
    CpldMb,
    CpldPdb,
    Psu(u32),
    PcieSwitch(u32),
    PcieRetimer(u32),
    HgxBmc,
    /// The OS of a DPU, installed from a BFB image.
    DpuOs,
    /// The image itself names what it updates.
    Unknown,
}

/// A firmware image for a multipart `UpdateService` upload.
pub struct FirmwareUpload {
    /// The image and the file name it is uploaded under.
    pub image: DataStream<Pin<Box<dyn UploadReader>>>,
    pub component: FirmwareComponent,
    /// Whether the image applies once uploaded rather than on the next reset,
    /// on BMCs that let the caller choose.
    pub apply_immediately: bool,
    pub timeout: Duration,
}

/// A firmware image the BMC fetches from `image_uri` through
/// `UpdateService.SimpleUpdate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageUpdate {
    pub image_uri: String,
    /// What the image updates. The standard driver sends only
    /// [`FirmwareComponent::Unknown`], leaving the target to the image; a
    /// BlueField also sends [`FirmwareComponent::DpuOs`] over HTTP to its
    /// `DPU_OS` target. A driver refuses any other component with
    /// [`PlatformError::Unsupported`] before sending a request.
    pub component: FirmwareComponent,
}

/// A firmware artifact on disk and how to upload it. Unlike a
/// [`FirmwareUpload`], whose stream one upload consumes, it can be kept,
/// cloned, and opened again for each upload.
#[derive(Clone, Debug)]
pub struct FirmwareFile {
    pub path: PathBuf,
    pub component: FirmwareComponent,
    pub apply_immediately: bool,
    pub timeout: Duration,
}

impl FirmwareFile {
    /// Opens the file as an upload of its whole length.
    pub async fn open(&self) -> std::io::Result<FirmwareUpload> {
        let file = File::open(&self.path).await?;
        let length = file.metadata().await?.len();
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let reader: Pin<Box<dyn UploadReader>> = Box::pin(file.compat());
        Ok(FirmwareUpload {
            image: DataStream::new(name, reader).with_content_length(length),
            component: self.component,
            apply_immediately: self.apply_immediately,
            timeout: self.timeout,
        })
    }
}

/// Firmware inventory and update operations.
///
/// Every operation defaults to delegating to [`Self::standard`], so a driver
/// implements only the operations its platform deviates on.
#[async_trait]
pub trait Firmware<B: Bmc>: Send + Sync {
    /// The driver every operation this driver does not implement delegates to.
    ///
    /// Vendor and model drivers return the capability's standard driver and
    /// implement only their deviations. The standard driver implements every
    /// operation and returns `self`.
    fn standard(&self) -> &dyn Firmware<B>;

    /// Every firmware inventory entry, with versions as the BMC reports them;
    /// only [`Self::inventory_member`] normalizes them.
    async fn inventory(
        &self,
        cx: &OpCx<'_, B>,
    ) -> Result<Vec<Arc<SoftwareInventory>>, PlatformError> {
        self.standard().inventory(cx).await
    }

    /// The update service's firmware inventory collection as the BMC sent
    /// it, including its count and continuation annotations, so a caller can
    /// check it is complete before reading members with
    /// [`Self::inventory_member`].
    async fn inventory_collection(&self, cx: &OpCx<'_, B>) -> Result<Value, PlatformError> {
        self.standard().inventory_collection(cx).await
    }

    /// The firmware inventory entry at `member`, a link its collection lists,
    /// with the version normalized as the platform requires.
    async fn inventory_member(
        &self,
        cx: &OpCx<'_, B>,
        member: &str,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        self.standard().inventory_member(cx, member).await
    }

    async fn multipart_update(
        &self,
        cx: &OpCx<'_, B>,
        upload: FirmwareUpload,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().multipart_update(cx, upload).await
    }

    /// Has the BMC fetch and install `update`, returning the Task it started.
    /// See [`ImageUpdate::component`] for the components a driver accepts.
    async fn simple_update(
        &self,
        cx: &OpCx<'_, B>,
        update: &ImageUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().simple_update(cx, update).await
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[tokio::test]
    async fn a_firmware_file_uploads_under_its_name_and_length() {
        let mut image = tempfile::Builder::new()
            .prefix("bmc-image-")
            .suffix(".fwpkg")
            .tempfile()
            .expect("temp file");
        image.write_all(b"firmware image").expect("write image");
        let file = FirmwareFile {
            path: image.path().to_path_buf(),
            component: FirmwareComponent::Bmc,
            apply_immediately: true,
            timeout: Duration::from_secs(5),
        };

        let upload = file.open().await.expect("opens");

        assert_eq!(
            Some(upload.image.name.as_str()),
            image.path().file_name().and_then(|name| name.to_str())
        );
        assert_eq!(upload.image.content_length, Some(14));
        assert_eq!(upload.component, FirmwareComponent::Bmc);
        assert!(upload.apply_immediately);
    }
}
