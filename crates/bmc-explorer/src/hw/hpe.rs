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
    // Serial console enabled:
    // Not implemented yet.
    //
    // Virtualization enabled:
    BiosAttr::new_str("IntelProcVtd", "Enabled"), // Intel
    BiosAttr::new_str("ProcAmdIoVt", "Enabled"),  // AMD
    BiosAttr::new_str("ProcVirtualization", "Enabled"), // iLO 7 Intel fallback
    // UEFI:
    // NICo expects DHCPv4 enabled even for IPv6 boot so the next
    // provisioning network can switch back to IPv4.
    BiosAttr::new_str("Dhcpv4", "Enabled"),
    BiosAttr::new_str("HttpSupport", "Auto"),
];
