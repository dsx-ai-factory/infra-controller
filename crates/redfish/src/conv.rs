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

//! Conversions from NICo's model into the BMC drivers' platform types.

use bmc_platform::FirmwareComponent;
use model::firmware::FirmwareComponentType;

pub trait IntoPlatform<T> {
    fn into_platform(self) -> T;
}

/// Firmware NICo tracks without a BMC update target of its own is left to the
/// image to name.
impl IntoPlatform<FirmwareComponent> for FirmwareComponentType {
    fn into_platform(self) -> FirmwareComponent {
        match self {
            FirmwareComponentType::Bmc => FirmwareComponent::Bmc,
            FirmwareComponentType::Uefi => FirmwareComponent::Uefi,
            FirmwareComponentType::CpldMb => FirmwareComponent::CpldMb,
            FirmwareComponentType::CpldPdb => FirmwareComponent::CpldPdb,
            FirmwareComponentType::HGXBmc => FirmwareComponent::HgxBmc,
            FirmwareComponentType::Cec
            | FirmwareComponentType::Nic
            | FirmwareComponentType::CombinedBmcUefi
            | FirmwareComponentType::Gpu
            | FirmwareComponentType::Cx7
            | FirmwareComponentType::Cx8
            | FirmwareComponentType::Drive { .. }
            | FirmwareComponentType::Unknown => FirmwareComponent::Unknown,
        }
    }
}
