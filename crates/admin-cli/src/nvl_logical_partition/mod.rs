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

mod create;
mod delete;
mod set_multicast_limit;
mod show;

use clap::Parser;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
pub(crate) enum Cmd {
    #[clap(about = "Display logical partition information")]
    Show(show::Args),
    #[clap(about = "Create logical partition")]
    Create(create::Args),
    #[clap(about = "Delete logical partition")]
    Delete(delete::Args),
    #[clap(
        about = "Set or clear the multicast groups limit override for new physical partitions",
        long_about = "Set or clear a logical partition's multicast groups limit override for new \
physical partitions. A host contributes its rack ID when it has one or its GPU chassis serial \
otherwise. The monitor considers eligible hosts assigned to the partition whose NVLink domain \
it knows at creation. It uses the first participating rack ID with an override in ascending \
string order. If no participating rack has an override, it checks participating chassis serials \
in ascending string order. With no applicable override, the monitor requests 56 multicast \
groups and retries with 0 if the domain lacks resources. The physical partition keeps its limit \
as hosts join and overrides change. To apply a new limit, use `nvl-partition recreate`. \
Requires administrator credentials."
    )]
    SetMulticastLimit(set_multicast_limit::Args),
}
