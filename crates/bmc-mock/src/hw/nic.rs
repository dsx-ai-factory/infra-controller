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

use mac_address::MacAddress;

use crate::redfish;
use crate::redfish::resource::Resource;

pub(crate) type SlotNumber = usize;

pub(crate) struct Nic<'a> {
    pub(crate) mac_address: MacAddress,
    pub(crate) serial_number: Option<Cow<'a, str>>,
    pub(crate) manufacturer: Option<Cow<'a, str>>,
    pub(crate) model: Option<Cow<'a, str>>,
    pub(crate) description: Option<Cow<'a, str>>,
    pub(crate) part_number: Option<Cow<'a, str>>,
    pub(crate) firmware_version: Option<Cow<'a, str>>,
}

impl Nic<'_> {
    pub(super) fn network_adapter_builder(
        &self,
        resource: &Resource,
    ) -> redfish::schema::network_adapter::NetworkAdapter {
        redfish::schema::network_adapter::NetworkAdapter {
            serial_number: self.serial_number.as_ref().map(|v| Some(v.to_string())),
            description: self.description.as_ref().map(|v| Some(v.to_string())),
            manufacturer: self.manufacturer.as_ref().map(|v| Some(v.to_string())),
            model: self.model.as_ref().map(|v| Some(v.to_string())),
            part_number: self.part_number.as_ref().map(|v| Some(v.to_string())),
            ..redfish::network_adapter::builder(resource)
        }
    }

    pub(super) fn pcie_device_builder(
        &self,
        resource: &Resource,
    ) -> redfish::schema::pcie_device::PcieDevice {
        redfish::schema::pcie_device::PcieDevice {
            serial_number: self.serial_number.as_ref().map(|v| Some(v.to_string())),
            description: self.description.as_ref().map(|v| Some(v.to_string())),
            manufacturer: self.manufacturer.as_ref().map(|v| Some(v.to_string())),
            model: self.model.as_ref().map(|v| Some(v.to_string())),
            part_number: self.part_number.as_ref().map(|v| Some(v.to_string())),
            firmware_version: self.firmware_version.as_ref().map(|v| Some(v.to_string())),
            ..redfish::pcie_device::builder(resource)
        }
    }

    pub(crate) fn rooftop(mac: MacAddress) -> Nic<'static> {
        let [a, b, c, d, e, f] = mac.bytes();
        let serial_number = Some(format!("RT{a:02X}{b:02X}{c:02X}{d:02X}{e:02X}{f:02X}").into());
        Nic {
            manufacturer: Some("Rooftop Technologies".into()),
            model: Some("Rooftop 10 Kilobit Ethernet Adapter".into()),
            serial_number,
            part_number: Some("31337".into()),
            description: None,
            firmware_version: None,
            mac_address: mac,
        }
    }
}
