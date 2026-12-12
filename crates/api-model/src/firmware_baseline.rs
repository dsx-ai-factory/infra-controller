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

use bmc_vendor::BMCVendor;
use carbide_uuid::device::DeviceId;
use carbide_uuid::rack::{RackId, RackProfileId};

/// The devices a firmware baseline assignment covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FirmwareBaselineScope {
    /// Devices in racks with this rack profile.
    RackProfile(RackProfileId),
    /// Machines outside racks whose explored report has this vendor and model.
    VendorModel {
        /// The report's vendor.
        vendor: BMCVendor,
        /// The report's model, matched case-insensitively.
        model: String,
    },
    /// Devices in this rack.
    Rack(RackId),
    /// One device.
    Device(DeviceId),
}

impl FirmwareBaselineScope {
    /// Whether this is a vendor-model scope covering a machine whose BMC
    /// report has `vendor` and `model`. A report also matches its vendor's
    /// firmware fallback, as host firmware configuration lookups do.
    pub fn covers_vendor_model(&self, vendor: BMCVendor, model: &str) -> bool {
        let Self::VendorModel {
            vendor: scope_vendor,
            model: scope_model,
        } = self
        else {
            return false;
        };
        scope_model.to_lowercase() == model.to_lowercase()
            && (*scope_vendor == vendor || vendor.firmware_fallback() == Some(*scope_vendor))
    }
}
