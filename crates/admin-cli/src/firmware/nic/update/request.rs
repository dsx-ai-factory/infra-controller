// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::HostMachineId;
use clap::Parser;
use eyre::{Context, eyre};
use rpc::forge::{NicFirmwareUpdateState, RequestNicFirmwareUpdateRequest};

use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Parser, Debug)]
#[command(
    long_about = "\
Queue an unassigned, allocatable Ready host for its configured NIC firmware. Core must enable \
NIC firmware updates. Conflicting maintenance prevents a new request. The host stays allocatable \
while pending. If allocation wins, Core withdraws the request. The update manager resolves the \
configured selection at admission and applies the same qualification and capacity limits as for \
automatic updates. The manager clears the request when the firmware is current or no selection applies. \
Core's internal RBAC requires an admin CLI operator identity (ForgeAdminCLI). Upgrade all Core replicas \
before using this command. Older replicas can return UNIMPLEMENTED or PERMISSION_DENIED.

Repeating an eligible pending request keeps its original initiator, timestamps and preparation. \
Once maintenance starts, this command cannot retarget it. The response shows the saved request. \
Use firmware nic update status on the same Core endpoint to follow it, including after a timeout. \
See firmware nic update --help for the client and server deadlines.

Put --format ascii-table (default), csv, json, or yaml and --output PATH before firmware. Output \
defaults to stdout. --output creates a new file before the request, even if the request fails. \
An existing path stops the command before it sends the request.",
    after_long_help = "\
EXAMPLES:

Request the configured NIC firmware on an idle host:
    $ nico-admin-cli firmware nic update request \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

"
)]
pub(crate) struct Args {
    #[arg(value_name = "HOST", help = "Stable or predicted host machine ID")]
    host: HostMachineId,
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let host = self.host;
        let call = ctx
            .api_client
            .0
            .request_nic_firmware_update(RequestNicFirmwareUpdateRequest {
                machine_id: Some(host.into()),
            });
        let response = super::wait_for_response(ctx.config.rpc_timeout(), call)
            .await
            .wrap_err_with(|| {
                format!("while attempting to request NIC firmware for {host} (a lost reply can follow a successful request, so run firmware nic update status {host} on the same endpoint before retrying)")
            })?;
        let acknowledgement = if response.state == i32::from(NicFirmwareUpdateState::Pending) {
            super::output::write_status(response, host, ctx).await
        } else {
            Err(eyre!(
                "server acknowledged the request with state {} (expected a pending request)",
                response.state
            )
            .into())
        };
        acknowledgement.wrap_err_with(|| {
            format!("while attempting to display the NIC firmware request acknowledgement for {host} (run firmware nic update status {host} on the same endpoint to read it again)")
        })?;
        Ok(())
    }
}
