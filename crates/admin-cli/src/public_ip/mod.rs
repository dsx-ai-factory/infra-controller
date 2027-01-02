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
mod output;
mod show;

use clap::Parser;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
#[command(after_long_help = "\
EXAMPLES:

List PublicIps:
    $ nico-admin-cli public-ip show

Show one PublicIp by ID:
    $ nico-admin-cli public-ip show 12345678-1234-5678-90ab-cdef01234567

Reserve a PublicIp in a VPC:
    $ nico-admin-cli public-ip create --tenant-organization-id <TENANT_ORGANIZATION_ID> \
    --vpc-id <VPC_ID> --address 203.0.113.10/32 --name tenant-ingress

Take a PublicIp from the site's pool for an instance and delete it with the instance:
    $ nico-admin-cli public-ip create --tenant-organization-id <TENANT_ORGANIZATION_ID> \
    --vpc-id <VPC_ID> --name tenant-ingress \
    --target-instance-id <INSTANCE_ID> --release-with-instance

List the PublicIps being deleted:
    $ nico-admin-cli public-ip show --state deleting

Delete a PublicIp:
    $ nico-admin-cli public-ip delete 12345678-1234-5678-90ab-cdef01234567

")]
#[clap(rename_all = "kebab_case")]
pub(crate) enum Cmd {
    /// List PublicIps or show one by ID
    Show(show::Args),
    /// Reserve a PublicIp in a VPC
    Create(create::Args),
    /// Delete a PublicIp
    Delete(delete::Args),
}
