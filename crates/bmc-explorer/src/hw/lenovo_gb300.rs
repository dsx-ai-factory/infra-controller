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

pub const EXPECTED_BIOS_ATTRS: [BiosAttr; 8] = [
    BiosAttr::new_str("PCIS007", "PCIS007Enabled"), // SR-IOV Support
    BiosAttr::new_int("LEM0001", 0),                // PXE retry count
    BiosAttr::new_str("NWSK000", "NWSK000Enabled"), // Network Stack
    IPV4_PXE,
    IPV4_HTTP,
    IPV6_PXE,
    IPV6_HTTP,
    BiosAttr::new_int("LEM0003", 50), // Infinite Boot
];

pub(super) const IPV4_BOOT_ATTRS: [BiosAttr; 4] = [IPV4_PXE, IPV4_HTTP, IPV6_PXE, IPV6_HTTP];

const IPV4_PXE: BiosAttr = BiosAttr::new_str("NWSK001", "NWSK001Disabled");
const IPV4_HTTP: BiosAttr = BiosAttr::new_str("NWSK006", "NWSK006Enabled");
const IPV6_PXE: BiosAttr = BiosAttr::new_str("NWSK002", "NWSK002Disabled");
const IPV6_HTTP: BiosAttr = BiosAttr::new_str("NWSK007", "NWSK007Disabled");
