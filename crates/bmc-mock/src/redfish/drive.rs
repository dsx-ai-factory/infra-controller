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

use std::borrow::Cow;

use super::schema::drive::Drive as DriveModel;
use crate::redfish;
use crate::redfish::ModelExt;

pub(super) fn chassis_collection(chassis_id: &str) -> redfish::Collection<'static> {
    let odata_id = format!("/redfish/v1/Chassis/{chassis_id}/Drives");
    redfish::Collection {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed("#DriveCollection.DriveCollection"),
        name: Cow::Borrowed("Drive Collection"),
    }
}

pub(crate) fn chassis_resource<'a>(chassis_id: &str, drive_id: &'a str) -> redfish::Resource<'a> {
    let odata_id = format!("/redfish/v1/Chassis/{chassis_id}/Drives/{drive_id}");
    redfish::Resource {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed(DriveModel::ODATA_TYPE),
        id: Cow::Borrowed(drive_id),
        name: Cow::Borrowed(drive_id),
    }
}

pub(crate) fn builder(resource: &redfish::Resource) -> DriveModel {
    DriveModel::new(
        resource.odata_id.as_ref(),
        resource.id.as_ref(),
        resource.name.as_ref(),
    )
}

pub(crate) struct Drive {
    pub(super) id: Cow<'static, str>,
    document: serde_json::Value,
}

impl Drive {
    pub(super) fn to_json(&self) -> serde_json::Value {
        self.document.clone()
    }
}

impl DriveModel {
    pub(crate) fn build(self) -> Drive {
        let id = Cow::Owned(self.id.clone());
        Drive {
            id,
            document: self.into_json(),
        }
    }
}
