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

use carbide_uuid::machine::MachineId;
use clap::Parser;
use rpc::forge::MarkDpuFencedRequest;

use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Parser, Debug)]
#[command(
    long_about = "Record a DPU as fenced: powered off or cut off from its uplinks.\n\nRun this only once the DPU is powered off or its uplinks are shut. Core then stops waiting for the DPU to drop released public addresses, internet links and GW slots. Core refuses a DPU listed in gw_dpus and one that reported recently.\n\nA fenced DPU that is powered on again can bring back the configuration it last applied, with addresses and slots Core has since given to others. Reprovision it before it returns, or keep its uplinks shut until it has reported a config from Core.",
    after_long_help = "\
EXAMPLES:

    $ nico-admin-cli dpu fenced fm100ds038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

"
)]
pub(crate) struct Args {
    #[clap(
        value_name = "DPU_MACHINE_ID",
        help = "The DPU that is powered off or cut off"
    )]
    dpu_machine_id: MachineId,
}

impl From<Args> for MarkDpuFencedRequest {
    fn from(args: Args) -> Self {
        Self {
            dpu_machine_id: Some(args.dpu_machine_id),
        }
    }
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let dpu_machine_id = self.dpu_machine_id;
        let request: MarkDpuFencedRequest = self.into();
        ctx.api_client.0.mark_dpu_fenced(request).await?;
        println!("recorded DPU {dpu_machine_id} as fenced");
        Ok(())
    }
}
