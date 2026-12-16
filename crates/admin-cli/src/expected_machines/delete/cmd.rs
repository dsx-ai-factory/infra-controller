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
use rpc::forge::ExpectedMachineRequest;

use crate::rpc::ApiClient;

pub(super) async fn delete(
    request: ExpectedMachineRequest,
    api_client: &ApiClient,
) -> color_eyre::Result<()> {
    api_client
        .0
        .delete_expected_machine(request)
        .await
        .wrap_err("delete expected machine")?;
    Ok(())
}
