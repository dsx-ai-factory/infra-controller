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

use clap::Parser;

#[derive(Parser, Debug)]
#[command(
    long_about = "Delete an extension service or selected Kubernetes Pod versions. The initial request fails while an instance retains an active or terminating attachment to the service or, for Kubernetes Pod services, to one of the selected versions. For a Kubernetes Pod service, Core commits the version or service deletion before the command returns, then attempts to delete stored registry credentials for the deleted versions. The command still succeeds if credential cleanup fails. For a DPF Helm chart service, \"Delete successful\" confirms that Core accepted the request. Cleanup continues asynchronously, and the service remains visible until cleanup completes. Use extension-service show to monitor deletion."
)]
#[command(after_long_help = "\
EXAMPLES:

Delete an entire extension service (all versions):
    $ nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567

Delete selected KubernetesPod versions (substitute returned version strings):
    $ nico-admin-cli extension-service delete --id 12345678-1234-5678-90ab-cdef01234567 \
    --versions V1-T1761856992374052,V2-T1761856992374053

")]
pub(crate) struct Args {
    #[clap(short = 'i', long = "id", help = "The extension service ID to delete")]
    service_id: String,

    #[clap(
        short = 'v',
        long,
        help = "Version strings to delete (omit to delete all versions). For a Kubernetes Pod service, a well-formed version string that does not exactly match an existing version deletes nothing, and the command still succeeds. For a DPF Helm chart service, supply at most one full `V1-T<timestamp>` string. Core ignores its timestamp.",
        value_delimiter = ','
    )]
    versions: Vec<String>,
}

impl From<Args> for ::rpc::forge::DeleteDpuExtensionServiceRequest {
    fn from(args: Args) -> Self {
        Self {
            service_id: args.service_id,
            versions: args.versions,
        }
    }
}
