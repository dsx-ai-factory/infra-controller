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
use eyre::WrapErr;

use crate::cfg::dispatch::Dispatch;
use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Dispatch, Parser, Debug)]
pub(crate) enum Cmd {
    #[clap(about = "Set a machine's standing waiver, replacing any earlier one")]
    Set(SetArgs),
    #[clap(about = "Clear a machine's standing waiver")]
    Clear(ClearArgs),
}

#[derive(Parser, Debug)]
#[command(
    long_about = "Set a machine's standing waiver, replacing any earlier one. While set, the machine's attestation failures do not block allocation, and failure alerts name the waiver. Refused while SPDM is disabled."
)]
#[command(after_long_help = "\
EXAMPLES:

Waive a machine's attestation failures:
    $ nico-admin-cli attestation spdm waiver set fm100hsag07peffp850l14kvmhrqjf9h6jslilfahaknhvb6sq786c0g3jg \
    --reason 'Known GPU firmware issue'

")]
pub(crate) struct SetArgs {
    #[clap(help = "Machine ID")]
    pub(super) machine_id: MachineId,
    #[clap(long, value_parser = parse_reason, help = "Why the failures are waived. Must not be empty")]
    pub(super) reason: String,
}

fn parse_reason(reason: &str) -> Result<String, String> {
    if reason.trim().is_empty() {
        return Err("reason must not be empty".to_string());
    }
    Ok(reason.to_string())
}

#[derive(Parser, Debug)]
#[command(
    long_about = "Clear a machine's standing waiver. Its attestation failures block allocation again. A machine without a waiver is left unchanged. Refused while SPDM is disabled."
)]
#[command(after_long_help = "\
EXAMPLES:

Clear a machine's standing waiver:
    $ nico-admin-cli attestation spdm waiver clear fm100hsag07peffp850l14kvmhrqjf9h6jslilfahaknhvb6sq786c0g3jg

")]
pub(crate) struct ClearArgs {
    #[clap(help = "Machine ID")]
    pub(super) machine_id: MachineId,
}

impl Run for SetArgs {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let waiver = ctx
            .api_client
            .0
            .set_attestation_standing_waiver(::rpc::forge::SetAttestationStandingWaiverRequest {
                machine_id: Some(self.machine_id),
                reason: self.reason,
            })
            .await
            .context("set the standing waiver")?;
        println!(
            "Standing waiver set by {} at {}: {}",
            waiver.set_by,
            waiver.set_at.unwrap_or_default(),
            waiver.reason
        );
        Ok(())
    }
}

impl Run for ClearArgs {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        ctx.api_client
            .0
            .clear_attestation_standing_waiver(self.machine_id)
            .await
            .context("clear the standing waiver")?;
        println!("Standing waiver cleared");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use carbide_uuid::machine::MachineId;
    use clap::Parser;
    use clap::error::ErrorKind;

    use super::Cmd as WaiverCmd;
    use crate::attestation::Cmd as AttestationCmd;
    use crate::attestation::spdm::Cmd as SpdmCmd;
    use crate::cfg::cli_options::{CliCommand, CliOptions};

    #[test]
    fn waiver_command_paths() {
        let machine_id = "fm100hsag07peffp850l14kvmhrqjf9h6jslilfahaknhvb6sq786c0g3jg";
        let expected: MachineId = machine_id.parse().unwrap();

        scenarios!(
            run = |args: &[&str]| {
                CliOptions::try_parse_from(
                    std::iter::once("nico-admin-cli").chain(args.iter().copied()),
                )
                .map(|options| {
                    let Some(CliCommand::Attestation(AttestationCmd::Spdm(SpdmCmd::Waiver(command)))) = options.commands else {
                        panic!("expected the public SPDM waiver command path");
                    };
                    match command {
                        WaiverCmd::Set(args) => (args.machine_id, Some(args.reason)),
                        WaiverCmd::Clear(args) => (args.machine_id, None),
                    }
                })
                .map_err(|error| error.kind())
            };
            "set" {
                &["attestation", "spdm", "waiver", "set", machine_id, "--reason", "known issue"][..]
                    => Yields((expected, Some("known issue".to_string()))),
                &["attestation", "spdm", "waiver", "set", machine_id][..]
                    => FailsWith(ErrorKind::MissingRequiredArgument),
                &["attestation", "spdm", "waiver", "set", machine_id, "--reason", " "][..]
                    => FailsWith(ErrorKind::ValueValidation),
            }
            "clear" {
                &["attestation", "spdm", "waiver", "clear", machine_id][..] => Yields((expected, None)),
            }
        );
    }
}
