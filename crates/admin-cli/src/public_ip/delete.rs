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

use carbide_uuid::public_ip::PublicIpId;
use clap::Parser;
use rpc::forge::PublicIpDeletionRequest;

use super::output::PublicIpOutput;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::{CarbideCliError, CarbideCliResult};

#[derive(Parser, Debug)]
pub(crate) struct Args {
    #[clap(value_name = "PUBLIC_IP_ID", help = "PublicIp to release")]
    public_ip_id: PublicIpId,
}

impl From<Args> for PublicIpDeletionRequest {
    fn from(args: Args) -> Self {
        Self {
            id: Some(args.public_ip_id),
        }
    }
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let request: PublicIpDeletionRequest = self.into();
        let response = ctx.api_client.0.delete_public_ip(request).await?;
        let public_ip = response.public_ip.ok_or_else(|| {
            CarbideCliError::GenericError(
                "the API did not return the released PublicIp".to_string(),
            )
        })?;

        PublicIpOutput::one(public_ip)
            .write(&ctx.config.format, &mut ctx.output_file)
            .await
    }
}
