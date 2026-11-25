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

use std::net::SocketAddr;

use tonic::metadata::MetadataValue;

use crate::api_client;

/// Calls `Version` once on each of `carbide_api_addrs` with `token` as an
/// `Authorization: Bearer` credential, so every server's bearer authentication
/// sees it. The call itself is made with the fixture's client certificate and
/// succeeds whether or not the token is accepted.
///
/// A server that cannot be called does not keep the token from the others:
/// every address is tried, and the error names each one that failed.
pub async fn present_bearer_token(
    carbide_api_addrs: &[SocketAddr],
    token: &str,
) -> eyre::Result<()> {
    let authorization: MetadataValue<_> = format!("Bearer {token}").parse()?;
    let mut failures = Vec::new();
    for address in carbide_api_addrs {
        let authorization = authorization.clone();
        let called = api_client::call(
            std::slice::from_ref(address),
            "Version",
            |mut client| async move {
                let mut request = tonic::Request::new(rpc::forge::VersionRequest {
                    display_config: false,
                });
                request
                    .metadata_mut()
                    .insert("authorization", authorization);
                client.version(request).await
            },
        )
        .await;
        if let Err(error) = called {
            failures.push(format!("{address}: {error:#}"));
        }
    }
    eyre::ensure!(
        failures.is_empty(),
        "could not present the bearer token to {} of {} API servers: {}",
        failures.len(),
        carbide_api_addrs.len(),
        failures.join("; ")
    );
    Ok(())
}
