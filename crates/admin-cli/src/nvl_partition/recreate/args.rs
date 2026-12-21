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

use carbide_uuid::nvlink::NvLinkPartitionId;
use clap::Parser;

#[derive(Parser, Debug)]
// Inherited output flags are accepted but have no effect on writes.
#[command(defer = |cmd| cmd.mut_args(|arg| match arg.get_id().as_str() {
    "extended" | "sort_by" => arg.hide(true),
    _ => arg,
}))]
#[command(after_long_help = "\
EXAMPLES:

Recreate a physical partition with its logical partition's current multicast groups limit:
    $ nico-admin-cli nvl-partition recreate \
    --id 12345678-1234-5678-90ab-cdef01234567 --confirm

")]
pub(crate) struct Args {
    /// ID of the physical NVLink partition.
    #[clap(long)]
    pub(super) id: NvLinkPartitionId,
    /// Confirm that the partition's GPUs lose NVLink connectivity until the
    /// monitor creates the replacement. If the domain lacks capacity for an
    /// explicit limit, the monitor retries on later passes and can succeed at
    /// the same limit when capacity becomes available.
    #[arg(long, required = true)]
    pub(super) confirm: bool,
}
