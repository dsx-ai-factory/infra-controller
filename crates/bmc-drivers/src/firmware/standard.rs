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
use nv_redfish::core::{Bmc, NoRepair, Raw};
use nv_redfish::schema::software_inventory::SoftwareInventory;
use nv_redfish::update_service::MultipartUpdateParameters;
use serde_json::Value;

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

    /// Reads the collection the update service links without the
    /// compatibility layer's repairs, so its completeness evidence is what
    /// the BMC sent.
    async fn inventory_collection(&self, cx: &OpCx<'_, B>) -> Result<Value, PlatformError> {
        let service = cx.update_service().await?.raw();
        let collection = service
            .firmware_inventory
            .as_ref()
            .ok_or(PlatformError::Unsupported)?;
        cx.bmc()
            .get::<Raw>(collection.id())
            .await
            .map(|collection| collection.value().clone())
            .map_err(|error| cx.map_bmc_error(error))
    }

    async fn inventory_member(
        &self,
        cx: &OpCx<'_, B>,
        member: &str,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        cx.firmware_inventory_member(member, &NoRepair).await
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

#[cfg(test)]
mod tests {
    use bmc_mock::test_support::TestBmc;
    use serde_json::json;

    use super::*;
    use crate::firmware::lenovo::xcc::XccFirmware;
    use crate::firmware::nvidia::openbmc::OpenBmcFirmware;
    use crate::test_support::{Fixture, path};

    const COLLECTION: &str = "/redfish/v1/UpdateService/FirmwareInventory";
    const MEMBER: &str = "/redfish/v1/UpdateService/FirmwareInventory/BMC_Firmware";

    fn fixture(vendor: &str, version: &str) -> Fixture {
        Fixture::new(vendor, "Product", "System_0", "BMC_0")
            .document(
                "/redfish/v1/UpdateService",
                json!({
                    "@odata.id": "/redfish/v1/UpdateService",
                    "Id": "UpdateService",
                    "Name": "Update Service",
                    "FirmwareInventory": {"@odata.id": COLLECTION},
                }),
            )
            .document(COLLECTION, collection())
            .document(
                MEMBER,
                json!({"@odata.id": MEMBER, "Id": "BMC_Firmware", "Name": "BMC", "Version": version}),
            )
    }

    fn collection() -> Value {
        json!({
            "@odata.id": COLLECTION,
            "Name": "Firmware Inventory",
            "Members": [{"@odata.id": MEMBER}],
            "Members@odata.count": 2,
            "Members@odata.nextLink": "/redfish/v1/UpdateService/FirmwareInventory?$skip=1",
        })
    }

    #[tokio::test]
    async fn the_collection_is_returned_as_sent_without_reading_members() {
        let bmc = fixture("Vendor", "1.0").build().await;
        let cx = bmc.cx().await;

        let read = StandardFirmware.inventory_collection(&cx).await;

        assert_eq!(read, Ok(collection()));
        assert!(
            bmc.requests().iter().all(|request| path(request) != MEMBER),
            "no member is read"
        );
    }

    #[tokio::test]
    async fn members_are_read_by_link_with_the_platform_version() {
        let cases: [(&str, &dyn Firmware<TestBmc>, &str, &str); 5] = [
            (
                "standard",
                &StandardFirmware,
                "GB200Nvl-25.06-2",
                "GB200Nvl-25.06-2",
            ),
            (
                "XCC keeps what follows the last dash",
                &XccFirmware,
                "TGE1-28L-1.00",
                "1.00",
            ),
            ("XCC without a dash", &XccFirmware, "4.10", "4.10"),
            (
                "OpenBMC drops the GB200Nvl- prefix",
                &OpenBmcFirmware,
                "GB200Nvl-25.06-2",
                "25.06-2",
            ),
            (
                "OpenBMC without the prefix",
                &OpenBmcFirmware,
                "1.2.3",
                "1.2.3",
            ),
        ];
        for (scenario, driver, reported, expected) in cases {
            let bmc = fixture("Vendor", reported).build().await;
            let cx = bmc.cx().await;

            let member = driver.inventory_member(&cx, MEMBER).await.expect(scenario);

            assert_eq!(member.id, "BMC_Firmware", "{scenario}");
            assert_eq!(
                member.version.as_ref().and_then(Option::as_deref),
                Some(expected),
                "{scenario}"
            );
        }
    }

    #[tokio::test]
    async fn release_dates_that_are_not_datetimes_read_as_absent() {
        for (scenario, vendor, reported, expected) in [
            ("Dell's placeholder", "Dell", "00:00:00Z", None),
            ("a date without a time", "Vendor", "2025-01-31", None),
            (
                "a datetime",
                "Vendor",
                "2025-01-31T00:00:00Z",
                Some("2025-01-31T00:00:00Z"),
            ),
        ] {
            let bmc = fixture(vendor, "1.0")
                .document(
                    MEMBER,
                    json!({
                        "@odata.id": MEMBER,
                        "@odata.type": "#SoftwareInventory.v1_4_0.SoftwareInventory",
                        "Id": "BMC_Firmware",
                        "Name": "BMC",
                        "Version": "1.0",
                        "ReleaseDate": reported,
                    }),
                )
                .build()
                .await;
            let cx = bmc.cx().await;

            let member = StandardFirmware
                .inventory_member(&cx, MEMBER)
                .await
                .expect(scenario);

            assert_eq!(
                member
                    .release_date
                    .flatten()
                    .map(|date| date.to_string())
                    .as_deref(),
                expected,
                "{scenario}"
            );
        }
    }
}
