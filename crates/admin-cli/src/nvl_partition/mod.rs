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

mod recreate;
mod show;

use clap::Parser;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
pub(crate) enum Cmd {
    #[clap(about = "Display NvLink partition information")]
    Show(show::Args),
    #[clap(
        about = "Recreate a partition so it gets its logical partition's current multicast groups limit (disruptive)",
        long_about = "Recreate a partition so it gets its logical partition's current multicast \
groups limit (disruptive). The partition's GPUs lose NVLink connectivity until the partition \
monitor creates the replacement, which gets a new ID. The monitor removes the partition's GPUs \
from it and attempts to create a replacement using the scope precedence described in \
`logical-partition set-multicast-limit`. With no applicable override, the monitor requests 56 \
multicast groups and retries with 0 if the domain lacks resources. To check the result, find \
the replacement's ID with `nvl-partition show`, then its limit with `nvl-partition show <ID>`. \
Requires administrator credentials."
    )]
    Recreate(recreate::Args),
}
