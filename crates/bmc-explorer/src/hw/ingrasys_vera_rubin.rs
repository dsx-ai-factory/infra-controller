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

use crate::hw::BiosAttr;

// Ingrasys Vera Rubin compute-tray host BMC: ServiceRoot Vendor "Ingrasys",
// Product "IGS-VR-NVL72". Its AMI BIOS reports GPU exposure as an
// enumeration and names the TPM setting TPMSecurityDeviceSupport, which BIOS
// Q31IG_06.07.01.08_03A0 lists in its registry but does not report.

pub const EXPECTED_BIOS_ATTRS: [BiosAttr; 3] = [
    BiosAttr::new_str("TPMSecurityDeviceSupport", "Enabled"),
    BiosAttr::new_str("EmbeddedUefiShell", "Disabled"),
    BiosAttr::new_str("GpuExposeAsPcie", "Enabled"),
];
