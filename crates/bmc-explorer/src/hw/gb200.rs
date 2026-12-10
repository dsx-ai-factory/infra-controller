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

pub const EXPECTED_BIOS_ATTRS: [BiosAttr; 5] = [
    BiosAttr::new_str("TPM", "Enabled"),
    BiosAttr::new_str("EmbeddedUefiShell", "Disabled"),
    // Enable Option ROM so that the DPU will show up in the Host's network device list
    // Otherwise, we will never see the DPU's Host PF MAC in the boot option list
    BiosAttr::new_bool("Socket0Pcie6DisableOptionROM", false),
    BiosAttr::new_bool("Socket1Pcie6DisableOptionROM", false),
    // Reset EGM hypervisor reserved memory to 0 during host sanitization
    BiosAttr::new_int("EGMHypervisorReservedMemory", 0),
];
