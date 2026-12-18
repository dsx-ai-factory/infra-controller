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

use bmc_drivers::CatalogError;
use bmc_platform::{
    DriverOutcome, Firmware, FirmwareComponent, FirmwareFile, ImageUpdate, PlatformError,
};
use bmc_runtime::BoundDriver;
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::model::ODataId;
use libredfish::model::service_root::RedfishVendor;
use libredfish::model::update_service::{ComponentType, TransferProtocolType};
use libredfish::{Redfish, RedfishError};
use nv_redfish::schema::software_inventory::SoftwareInventory;
use serde_json::Value;
use tokio::fs::File;

use crate::BackendBmc;
use crate::convert::{platform_error, software_inventory_from_libredfish};
use crate::status::redfish_task;

const FIRMWARE_INVENTORY_URI: &str = "/redfish/v1/UpdateService/FirmwareInventory";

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
    /// See [`Firmware::inventory`]. libredfish reads each member the
    /// collection lists; any member it fails to read fails the inventory.
    /// Unlike the drivers, it normalizes versions as its vendor client does,
    /// so Lenovo XCC and NVIDIA OpenBMC versions differ between the two.
    pub async fn inventory(&self) -> Result<Vec<Arc<SoftwareInventory>>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let ids = client
                    .get_software_inventories()
                    .await
                    .map_err(platform_error)?;
                let mut inventories = Vec::with_capacity(ids.len());
                for id in &ids {
                    let inventory = client.get_firmware(id).await.map_err(platform_error)?;
                    inventories.push(software_inventory_from_libredfish(inventory)?);
                }
                Ok(inventories)
            }
            Self::Drivers(firmware) => firmware.inventory().await,
        }
    }

    /// See [`Firmware::inventory_collection`]. libredfish reads the standard
    /// collection URI.
    pub async fn inventory_collection(&self) -> Result<Value, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let collection = client
                    .get_resource(ODataId {
                        odata_id: FIRMWARE_INVENTORY_URI.into(),
                    })
                    .await
                    .map_err(platform_error)?;
                serde_json::from_str(collection.raw.get()).map_err(|error| {
                    PlatformError::InvalidResponse {
                        message: format!("firmware inventory collection: {error}"),
                    }
                })
            }
            Self::Drivers(firmware) => firmware.inventory_collection().await,
        }
    }

    /// See [`Firmware::inventory_member`]. libredfish reads only members of
    /// the standard collection, normalizing versions as its vendor client does.
    pub async fn inventory_member(
        &self,
        member: &str,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let id = member
                    .strip_prefix(FIRMWARE_INVENTORY_URI)
                    .and_then(|id| id.strip_prefix('/'))
                    .ok_or(PlatformError::Unsupported)?;
                software_inventory_from_libredfish(
                    client.get_firmware(id).await.map_err(platform_error)?,
                )
            }
            Self::Drivers(firmware) => firmware.inventory_member(member).await,
        }
    }

    /// See [`Firmware::multipart_update`]. libredfish returns the id of the
    /// Task it started. libredfish has no multipart upload for a Lenovo GB300,
    /// so as its firmware driver does, a BMC image or one that names its own
    /// target goes to the `HttpPushUri`; libredfish posts to a fixed URI, so
    /// only to a BMC that advertises it.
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
            FirmwareComponent::DpuOs => return Err(PlatformError::Unsupported),
        };
        let task = match client
            .update_firmware_multipart(&file.path, file.apply_immediately, file.timeout, component)
            .await
        {
            Err(RedfishError::NotSupported(_))
                if matches!(
                    file.component,
                    FirmwareComponent::Bmc | FirmwareComponent::Unknown
                ) && client.std_redfish().vendor == Some(RedfishVendor::LenovoGB300) =>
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

    /// See [`Firmware::simple_update`]. libredfish installs only a DPU OS
    /// image, as the BlueField firmware driver sends it, and returns the Task
    /// it started.
    pub async fn simple_update(
        &self,
        update: &ImageUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        match self {
            Self::Libredfish(client) if update.component == FirmwareComponent::DpuOs => client
                .update_firmware_simple_update(
                    &update.image_uri,
                    vec!["redfish/v1/UpdateService/FirmwareInventory/DPU_OS".to_string()],
                    TransferProtocolType::HTTP,
                )
                .await
                .map(|task| DriverOutcome::accepted(redfish_task(&task.id)))
                .map_err(platform_error),
            Self::Libredfish(_) => Err(PlatformError::Unsupported),
            Self::Drivers(firmware) => firmware.simple_update(update).await,
        }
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
    async fn libredfish_uploads_are_tracked_as_their_tasks() {
        let sim = Arc::new(RedfishSim::default());
        sim.set_firmware_upload_delay(Duration::ZERO);
        let access = BmcAccessInfo {
            host: "127.0.0.1".to_string(),
            port: Some(443),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 2]),
        };
        let bmc = BackendBmc::from(sim.client_by_info(&access).await.expect("sim client"));
        let firmware = bmc.firmware().expect("firmware");

        let multipart = firmware
            .multipart_update(&FirmwareFile {
                path: "unused-by-simulator".into(),
                component: FirmwareComponent::Bmc,
                apply_immediately: true,
                timeout: Duration::from_secs(5),
            })
            .await;
        let simple = firmware
            .simple_update(&ImageUpdate {
                image_uri: "http://images.invalid/forge.bfb".to_string(),
                component: FirmwareComponent::DpuOs,
            })
            .await;

        let task = Ok(DriverOutcome::accepted(redfish_task("0")));
        assert_eq!(multipart, task, "multipart");
        assert_eq!(simple, task, "SimpleUpdate of a DPU OS image");
    }

    #[tokio::test]
    async fn libredfish_inventory_reads_every_listed_member() {
        let sim = Arc::new(RedfishSim::default());
        let access = BmcAccessInfo {
            host: "127.0.0.1".to_string(),
            port: Some(443),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 2]),
        };
        let bmc = BackendBmc::from(sim.client_by_info(&access).await.expect("sim client"));

        let inventory = bmc
            .firmware()
            .expect("firmware")
            .inventory()
            .await
            .expect("inventory");

        let read: Vec<_> = inventory
            .iter()
            .map(|entry| {
                (
                    entry.id.as_str(),
                    entry.version.as_ref().and_then(Option::as_deref),
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                ("BMC_Firmware", Some("BF-24.10-17")),
                ("Bluefield_FW_ERoT", Some("00.02.0180.0000")),
                ("DPU_NIC", Some("32.39.2048")),
            ]
        );
    }
}
