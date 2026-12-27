/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Storage resources reached from the selected ComputerSystem.

use bmc_platform::{OpCx, PlatformError};
use nv_redfish::computer_system::{Storage, StorageLink};
use nv_redfish::core::Bmc;

/// Storage-controller discovery shared by storage operations.
pub(super) trait RedfishStorageExt<B: Bmc> {
    /// Lazy links to the selected system's storage controllers, read without
    /// `$expand`; empty when the system advertises no storage collection.
    async fn storage_links(&self) -> Result<Vec<StorageLink<B>>, PlatformError>;

    /// Finds a controller by its URI identifier; a missing id is an invalid response.
    async fn storage_controller(&self, controller_id: &str) -> Result<Storage<B>, PlatformError>;
}

impl<B: Bmc> RedfishStorageExt<B> for OpCx<'_, B> {
    async fn storage_links(&self) -> Result<Vec<StorageLink<B>>, PlatformError> {
        Ok(self
            .system()
            .await?
            .storage_links()
            .await
            .map_err(|error| self.map_redfish_error(error))?
            .unwrap_or_default())
    }

    async fn storage_controller(&self, controller_id: &str) -> Result<Storage<B>, PlatformError> {
        if let Some(link) = self
            .storage_links()
            .await?
            .into_iter()
            .find(|link| link.odata_id().last_segment() == Some(controller_id))
        {
            return link
                .upgrade::<Storage<B>>()
                .await
                .map_err(|error| self.map_redfish_error(error));
        }

        Err(PlatformError::InvalidResponse {
            message: format!("storage controller {controller_id} was not found"),
        })
    }
}
