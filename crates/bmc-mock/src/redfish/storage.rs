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

use super::schema::storage::{Links, Storage as StorageModel};
use crate::redfish;
use crate::redfish::ModelExt;

pub(super) fn system_collection(system_id: &str) -> redfish::Collection<'static> {
    let odata_id = format!("/redfish/v1/Systems/{system_id}/Storage");
    redfish::Collection {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed("#StorageCollection.StorageCollection"),
        name: Cow::Borrowed("Storage Collection"),
    }
}

pub(super) fn system_resource<'a>(system_id: &str, storage_id: &'a str) -> redfish::Resource<'a> {
    let odata_id = format!("/redfish/v1/Systems/{system_id}/Storage/{storage_id}");
    redfish::Resource {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed(StorageModel::ODATA_TYPE),
        name: Cow::Borrowed("Storage"),
        id: Cow::Borrowed(storage_id),
    }
}

pub(crate) struct Storage {
    pub(crate) id: Cow<'static, str>,
    /// `@odata.id`s of drives served by this storage resource.
    pub(crate) drives: Vec<Cow<'static, str>>,
    /// `@odata.id`s of enclosures holding those drives.
    pub(crate) enclosures: Vec<Cow<'static, str>>,
}

impl Storage {
    pub(crate) fn new(id: impl Into<Cow<'static, str>>) -> Self {
        Self {
            id: id.into(),
            drives: Vec::new(),
            enclosures: Vec::new(),
        }
    }

    pub(super) fn to_json(&self, system_id: &str) -> serde_json::Value {
        let resource = system_resource(system_id, &self.id);
        StorageModel::new(
            resource.odata_id.as_ref(),
            resource.id.as_ref(),
            resource.name.as_ref(),
        )
        .drives(self.drives.iter().map(|odata_id| odata_id.as_ref()))
        .drives_count(self.drives.len() as u64)
        .links(Links::new().enclosures(self.enclosures.iter().map(|odata_id| odata_id.as_ref())))
        .status(redfish::resource::Status::Ok.into())
        .into_json()
    }
}
