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

use carbide_uuid::instance::InstanceId;
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use clap::{Parser, ValueEnum};
use rpc::forge::{PublicIpSearchFilter, PublicIpState, PublicIpsByIdsRequest};

use super::output::PublicIpOutput;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Parser, Debug)]
pub(crate) struct Args {
    #[clap(
        value_name = "PUBLIC_IP_ID",
        help = "PublicIp ID to show; omit to search",
        conflicts_with_all = ["vpc_id", "target_instance_id", "state"]
    )]
    public_ip_id: Option<PublicIpId>,

    #[clap(long, value_name = "VPC_ID", help = "Filter by owning VPC")]
    vpc_id: Option<VpcId>,

    #[clap(
        long = "target-instance-id",
        value_name = "INSTANCE_ID",
        help = "Filter by attached instance"
    )]
    target_instance_id: Option<InstanceId>,

    #[clap(long, value_enum, help = "Filter by state")]
    state: Option<StateArg>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
#[clap(rename_all = "kebab_case")]
enum StateArg {
    Pending,
    Ready,
    Error,
    Deleting,
}

impl From<StateArg> for PublicIpState {
    fn from(value: StateArg) -> Self {
        match value {
            StateArg::Pending => Self::Pending,
            StateArg::Ready => Self::Ready,
            StateArg::Error => Self::Error,
            StateArg::Deleting => Self::Deleting,
        }
    }
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let public_ip_ids = if let Some(id) = self.public_ip_id {
            vec![id]
        } else {
            let filter = PublicIpSearchFilter {
                vpc_id: self.vpc_id,
                target_instance_id: self.target_instance_id,
                state: self.state.map(|state| PublicIpState::from(state) as i32),
            };
            ctx.api_client
                .0
                .find_public_ip_ids(filter)
                .await?
                .public_ip_ids
        };

        if public_ip_ids.is_empty() {
            return PublicIpOutput::many(Vec::new())
                .write(&ctx.config.format, &mut ctx.output_file)
                .await;
        }

        let public_ips = ctx
            .api_client
            .0
            .find_public_ips_by_ids(PublicIpsByIdsRequest { public_ip_ids })
            .await?
            .public_ips;

        PublicIpOutput::many(public_ips)
            .write(&ctx.config.format, &mut ctx.output_file)
            .await
    }
}
