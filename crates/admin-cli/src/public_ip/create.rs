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
use clap::Parser;
use rpc::forge::{Metadata, PublicIpCreationRequest};

use super::output::PublicIpOutput;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;
use crate::metadata::parse_rpc_labels;

#[derive(Parser, Debug)]
pub(crate) struct Args {
    #[clap(
        long,
        visible_alias = "tenant-org-id",
        value_name = "TENANT_ORGANIZATION_ID",
        help = "Tenant organization that owns the VPC and the target instance"
    )]
    tenant_organization_id: String,

    #[clap(long, value_name = "VPC_ID", help = "VPC that will own the public IP")]
    vpc_id: VpcId,

    #[clap(
        long,
        value_name = "CIDR",
        help = "Public host address (/32 or /128); omit to take one from the site's public IP pool"
    )]
    address: Option<String>,

    #[clap(long, value_name = "NAME", help = "PublicIp name")]
    name: String,

    #[clap(long, value_name = "DESCRIPTION", help = "PublicIp description")]
    description: Option<String>,

    #[clap(
        long = "target-instance-id",
        value_name = "INSTANCE_ID",
        help = "Instance the address translates 1:1 to; omit to reserve the address only"
    )]
    target_instance_id: Option<InstanceId>,

    #[clap(
        long,
        requires = "target_instance_id",
        help = "Delete the PublicIp when its target instance is deleted"
    )]
    release_with_instance: bool,

    #[clap(
        long = "label",
        value_name = "KEY[:VALUE]",
        action = clap::ArgAction::Append,
        help = "Metadata label; repeat this option to add more than one"
    )]
    labels: Vec<String>,

    #[clap(
        long,
        value_name = "PUBLIC_IP_ID",
        help = "Use this PublicIp ID instead of generating one locally"
    )]
    public_ip_id: Option<PublicIpId>,
}

impl From<Args> for PublicIpCreationRequest {
    fn from(args: Args) -> Self {
        Self {
            id: args.public_ip_id,
            vpc_id: Some(args.vpc_id),
            address: args.address.unwrap_or_default(),
            target_instance_id: args.target_instance_id,
            release_with_instance: args.release_with_instance,
            metadata: Some(Metadata {
                name: args.name,
                description: args.description.unwrap_or_default(),
                labels: parse_rpc_labels(args.labels),
            }),
            tenant_organization_id: args.tenant_organization_id,
        }
    }
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let request: PublicIpCreationRequest = self.into();
        let public_ip = ctx.api_client.0.create_public_ip(request).await?;

        PublicIpOutput::one(public_ip)
            .write(&ctx.config.format, &mut ctx.output_file)
            .await
    }
}
