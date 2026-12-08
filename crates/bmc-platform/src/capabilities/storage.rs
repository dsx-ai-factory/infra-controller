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

use async_trait::async_trait;
use nv_redfish::core::Bmc;
use serde::{Deserialize, Serialize};

use crate::{DriverOutcome, OpCx, PlatformError};

/// A boot-storage controller reported by a platform driver.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BootController {
    /// The controller identifier accepted by storage operations.
    pub id: String,
    /// The reported drive count, or `None` when the backend cannot determine it.
    ///
    /// Both backends use `None` when the BMC omits or nulls `Drives`; libredfish
    /// also uses it when the controller detail resource cannot be read.
    pub drive_count: Option<usize>,
}

/// Boot-storage controller lifecycle operations.
#[async_trait]
pub trait Storage<B: Bmc>: Send + Sync {
    /// Returns the boot controller, or `None` when there is none.
    ///
    /// `drive_count` is `Some`, including `Some(0)`, when the BMC reports its
    /// drives. Both backends use `None` when the drive list is missing or null;
    /// libredfish also uses it when the controller detail resource cannot be
    /// read.
    async fn boot_controller(
        &self,
        cx: &OpCx<'_, B>,
    ) -> Result<Option<BootController>, PlatformError>;

    async fn decommission_controller(
        &self,
        cx: &OpCx<'_, B>,
        controller_id: &str,
    ) -> Result<DriverOutcome, PlatformError>;

    async fn create_volume(
        &self,
        cx: &OpCx<'_, B>,
        controller_id: &str,
        volume_name: &str,
    ) -> Result<DriverOutcome, PlatformError>;
}
