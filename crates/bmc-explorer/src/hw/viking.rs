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

pub const EXPECTED_BIOS_ATTRS: [BiosAttr; 13] = [
    // Serial console enabled:
    BiosAttr::new_bool("AcpiSpcrConsoleRedirectionEnable", true),
    BiosAttr::new_bool("ConsoleRedirectionEnable0", true),
    BiosAttr::new_str("AcpiSpcrPort", "COM0"),
    BiosAttr::new_str("AcpiSpcrFlowControl", "None"),
    BiosAttr::new_str("AcpiSpcrBaudRate", "115200"),
    BiosAttr::new_str("BaudRate0", "115200"),
    // Virtualization enabled:
    BiosAttr::new_str("SriovSupport", "Enabled"), // sic! Enabled
    BiosAttr::new_str("VTdSupport", "Enable"),    // sic! Enable
    // HTTP/PXE:
    IPV4_HTTP,
    IPV4_PXE,
    IPV6_HTTP,
    IPV6_PXE,
    // Infinite boot:
    BiosAttr::new_str("NvidiaInfiniteboot", "Enable"), // sic! Enable
];

pub(super) const IPV4_BOOT_ATTRS: [BiosAttr; 4] = [IPV4_HTTP, IPV4_PXE, IPV6_HTTP, IPV6_PXE];

const IPV4_HTTP: BiosAttr = BiosAttr::new_str("Ipv4Http", "Enabled");
const IPV4_PXE: BiosAttr = BiosAttr::new_str("Ipv4Pxe", "Disabled");
const IPV6_HTTP: BiosAttr = BiosAttr::new_str("Ipv6Http", "Enabled");
const IPV6_PXE: BiosAttr = BiosAttr::new_str("Ipv6Pxe", "Disabled");
