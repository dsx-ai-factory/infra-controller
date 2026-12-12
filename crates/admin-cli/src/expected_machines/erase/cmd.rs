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

use color_eyre::eyre::WrapErr;
use rpc::forge::ExpectedMachineList;

use crate::rpc::ApiClient;

pub(super) async fn erase(api_client: &ApiClient, allow_delete: bool) -> color_eyre::Result<()> {
    if allow_delete {
        api_client
            .0
            .replace_all_expected_machines(ExpectedMachineList {
                expected_machines: Vec::new(),
                allow_delete_with_actual_inventory: true,
            })
            .await
            .wrap_err("erase expected machines with the actual inventory override")?;
    } else {
        api_client
            .0
            .delete_all_expected_machines()
            .await
            .wrap_err("erase expected machines")?;
    }
    Ok(())
}
