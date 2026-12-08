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

use bmc_drivers::CatalogError;
use bmc_platform::{DriverOutcome, Firmware, FirmwareComponent, FirmwareFile, PlatformError};
use bmc_runtime::BoundDriver;
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::model::service_root::RedfishVendor;
use libredfish::model::update_service::ComponentType;
use libredfish::{Redfish, RedfishError};
use tokio::fs::File;

use crate::BackendBmc;
use crate::convert::platform_error;
use crate::status::redfish_task;

impl BackendBmc {
    /// See [`bmc_runtime::ConnectedBmc::firmware`].
    pub fn firmware(&self) -> Result<BackendFirmware<'_>, CatalogError> {
        match self {
            Self::Libredfish(client) => Ok(BackendFirmware::Libredfish(client.as_ref())),
            Self::Drivers(bmc) => bmc.firmware().map(BackendFirmware::Drivers),
        }
    }
}

/// The firmware operations of a [`BackendBmc`].
pub enum BackendFirmware<'a> {
    Libredfish(&'a dyn Redfish),
    Drivers(BoundDriver<'a, dyn Firmware<RedfishBmc>, RedfishBmc>),
}

impl BackendFirmware<'_> {
    /// See [`Firmware::multipart_update`]. libredfish returns the id of the
    /// Task it started. libredfish has no multipart upload for a Lenovo GB300,
    /// so as its firmware driver does, a BMC image goes to the `HttpPushUri`;
    /// libredfish posts to a fixed URI, so only to a BMC that advertises it.
    pub async fn multipart_update(
        &self,
        file: &FirmwareFile,
    ) -> Result<DriverOutcome, PlatformError> {
        // A local file failure, classified as libredfish classifies its own.
        let file_error = |error: std::io::Error| PlatformError::InvalidResponse {
            message: format!("firmware image {}: {error}", file.path.display()),
        };
        let client = match self {
            Self::Libredfish(client) => *client,
            Self::Drivers(firmware) => {
                return firmware
                    .multipart_update(file.open().await.map_err(file_error)?)
                    .await;
            }
        };
        let component = match file.component {
            FirmwareComponent::Bmc => ComponentType::BMC,
            FirmwareComponent::Uefi => ComponentType::UEFI,
            FirmwareComponent::ErotBmc => ComponentType::EROTBMC,
            FirmwareComponent::ErotBios => ComponentType::EROTBIOS,
            FirmwareComponent::CpldMid => ComponentType::CPLDMID,
            FirmwareComponent::CpldMb => ComponentType::CPLDMB,
            FirmwareComponent::CpldPdb => ComponentType::CPLDPDB,
            FirmwareComponent::Psu(num) => ComponentType::PSU { num },
            FirmwareComponent::PcieSwitch(num) => ComponentType::PCIeSwitch { num },
            FirmwareComponent::PcieRetimer(num) => ComponentType::PCIeRetimer { num },
            FirmwareComponent::HgxBmc => ComponentType::HGXBMC,
            FirmwareComponent::Unknown => ComponentType::Unknown,
        };
        let task = match client
            .update_firmware_multipart(&file.path, file.apply_immediately, file.timeout, component)
            .await
        {
            Err(RedfishError::NotSupported(_))
                if file.component == FirmwareComponent::Bmc
                    && client.std_redfish().vendor == Some(RedfishVendor::LenovoGB300) =>
            {
                let service = client.get_update_service().await.map_err(platform_error)?;
                if service.http_push_uri != "/redfish/v1/UpdateService" {
                    return Err(PlatformError::Unsupported);
                }
                let image = File::open(&file.path).await.map_err(file_error)?;
                client.update_firmware(image).await.map(|task| task.id)
            }
            result => result,
        };
        task.map(|task_id| DriverOutcome::accepted(redfish_task(&task_id)))
            .map_err(platform_error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use carbide_redfish::libredfish::RedfishClientPool;
    use carbide_redfish::libredfish::test_support::RedfishSim;
    use carbide_utils::redfish::BmcAccessInfo;
    use mac_address::MacAddress;

    use super::*;

    #[tokio::test]
    async fn a_libredfish_multipart_upload_is_tracked_as_its_task() {
        let sim = Arc::new(RedfishSim::default());
        sim.set_firmware_upload_delay(Duration::ZERO);
        let access = BmcAccessInfo {
            host: "127.0.0.1".to_string(),
            port: Some(443),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 2]),
        };
        let bmc = BackendBmc::from(sim.client_by_info(&access).await.expect("sim client"));

        let outcome = bmc
            .firmware()
            .expect("firmware")
            .multipart_update(&FirmwareFile {
                path: "unused-by-simulator".into(),
                component: FirmwareComponent::Bmc,
                apply_immediately: true,
                timeout: Duration::from_secs(5),
            })
            .await;

        assert_eq!(outcome, Ok(DriverOutcome::accepted(redfish_task("0"))));
    }
}
