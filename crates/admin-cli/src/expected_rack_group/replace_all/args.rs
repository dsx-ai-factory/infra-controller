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

use clap::Parser;

#[derive(Parser, Debug)]
// Inherited output flags are accepted but have no effect on writes.
#[command(defer = |cmd| cmd.mut_args(|arg| match arg.get_id().as_str() {
    "extended" | "sort_by" => arg.hide(true),
    _ => arg,
}))]
#[command(after_long_help = "\
EXAMPLES:

Replace all expected rack groups from a JSON file:
    $ nico-admin-cli expected-rack-group replace-all --filename ./rack-groups.json

File shape (an empty expected_rack_groups array clears all groups):
    {\"expected_rack_groups\":[{\"rack_group_id\":\"nvl5-gp1-jhb01\",\"protocol\":\"\",\"topology\":\"gb200_nvl72r1_c2g4\",\"racks\":[]}]}

The optional expected_rack_groups_count must equal the array length.
metadata uses name, description, and labels as [{\"key\":\"location.datacenter\",\"value\":\"JHB01\"}].

")]
pub(crate) struct Args {
    /// JSON inventory file. Missing racks/metadata default to empty.
    ///
    /// The root object contains expected_rack_groups, an array of objects with
    /// rack_group_id, protocol, topology, racks, and metadata. The optional
    /// expected_rack_groups_count must match the array length. An empty array
    /// clears all groups.
    ///
    /// Each rack has rack_id and members. Each member requires type, manufacturer, id,
    /// and position. Specify the rack-unit (U) position as an integer from 0 to 4294967295.
    /// Each group requires a protocol string. Use an empty string to leave it unspecified.
    /// Metadata contains name, description, and labels as an array of {key, value} objects.
    /// To export the full list, run --format json expected-rack-group show without a group ID.
    /// If a saved export contains cartridge_index, replace that key with position
    /// and use the rack-unit value from your inventory. Fill in missing or null
    /// positions before replacement.
    #[arg(short, long)]
    pub(super) filename: String,
}
