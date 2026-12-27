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

use eyre::WrapErr as _;

use super::args::Args;
use crate::errors::CarbideCliResult;
use crate::rpc::ApiClient;

pub(super) async fn handle_recreate(args: Args, api_client: &ApiClient) -> CarbideCliResult<()> {
    api_client
        .0
        .recreate_nv_link_partition(::rpc::forge::RecreateNvLinkPartitionRequest {
            id: Some(args.id),
        })
        .await
        .wrap_err("recreate the NVLink partition")?;
    println!(
        "NVLink partition {} record removed. The partition monitor will try to create a replacement at its logical partition's current multicast groups limit, retrying on later passes if a create fails.",
        args.id
    );
    println!(
        "After the monitor creates a replacement, find its new ID with `nico-admin-cli nvl-partition show` and check its limit with `nico-admin-cli nvl-partition show <NEW_ID>`."
    );
    Ok(())
}
