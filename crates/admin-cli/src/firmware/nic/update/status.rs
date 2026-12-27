// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::HostMachineId;
use clap::Parser;
use eyre::Context;
use rpc::forge::GetNicFirmwareUpdateStatusRequest;

use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Parser, Debug)]
#[command(
    long_about = "\
Read the host ID, idle request state, initiator, request and start times, and the host controller's \
state and reason. An active request can also have a firmware operation ID, phase and diagnostic. \
Status is available even when new updates are disabled. Core reads its saved state without \
contacting Scout. An unknown host fails. Core's internal RBAC requires an admin CLI operator \
identity (ForgeAdminCLI). Upgrade all Core replicas before using this command. Older replicas \
can return UNIMPLEMENTED or PERMISSION_DENIED. See firmware nic update --help for the client \
and server deadlines.

NoRequest means no idle request is saved. Core clears a request after completion, when firmware \
is current or no selection applies, or when allocation, reset, or retirement withdraws it. \
Installed firmware can still differ from the configured selection. Use firmware nic desired HOST \
to inspect the selection and machine states HOST for the current lifecycle state. The host state \
and reason remain available without an idle request.

Put --format ascii-table (default), csv, json, or yaml and --output PATH before firmware. ASCII \
and CSV show field/value pairs. JSON and YAML return one status object with the controller outcome \
name and optional message in state_reason. An empty cell or null means the value is absent. Older \
saved requests can lack the queue or start time. Output defaults to stdout. --output creates a new \
file before the read, even if the read fails. An existing path stops the command before it reads status.",
    after_long_help = "\
EXAMPLES:

Inspect the request and the last recorded blocker:
    $ nico-admin-cli firmware nic update status \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

Read the saved status as JSON:
    $ nico-admin-cli --format json firmware nic update status \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

"
)]
pub(crate) struct Args {
    #[arg(value_name = "HOST", help = "Stable or predicted host machine ID")]
    host: HostMachineId,
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let call =
            ctx.api_client
                .0
                .get_nic_firmware_update_status(GetNicFirmwareUpdateStatusRequest {
                    machine_id: Some(self.host.into()),
                });
        let response = super::wait_for_response(ctx.config.rpc_timeout(), call)
            .await
            .wrap_err_with(|| {
                format!(
                    "while attempting to read NIC firmware update status for {}",
                    self.host
                )
            })?;
        super::output::write_status(response, self.host, ctx)
            .await
            .wrap_err_with(|| {
                format!(
                    "while attempting to display NIC firmware update status for {}",
                    self.host
                )
            })?;
        Ok(())
    }
}
