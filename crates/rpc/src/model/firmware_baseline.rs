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

use model::firmware_baseline::FirmwareBaselineScope;
use model::rack_type::RackCapabilityType;

use crate as rpc;
use crate::forge::firmware_baseline_scope::Scope;

impl From<RackCapabilityType> for rpc::forge::RackCapabilityType {
    fn from(value: RackCapabilityType) -> Self {
        match value {
            RackCapabilityType::Compute => Self::Compute,
            RackCapabilityType::Switch => Self::Switch,
            RackCapabilityType::PowerShelf => Self::PowerShelf,
        }
    }
}

impl From<FirmwareBaselineScope> for rpc::forge::FirmwareBaselineScope {
    fn from(value: FirmwareBaselineScope) -> Self {
        let scope = match value {
            FirmwareBaselineScope::RackProfile(id) => Scope::RackProfileId(id),
            FirmwareBaselineScope::VendorModel { vendor, model } => {
                Scope::VendorModel(rpc::forge::FirmwareBaselineVendorModel {
                    vendor: vendor.to_pascalcase(),
                    model,
                })
            }
            FirmwareBaselineScope::Rack(id) => Scope::RackId(id),
            FirmwareBaselineScope::Device(id) => Scope::DeviceId(id),
        };
        Self { scope: Some(scope) }
    }
}
