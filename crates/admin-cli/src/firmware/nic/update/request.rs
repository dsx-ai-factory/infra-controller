// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_uuid::machine::HostMachineId;
use clap::Parser;
use eyre::Context;
use rpc::forge::RequestNicFirmwareUpdateRequest;

use crate::cfg::run::Run;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

#[derive(Parser, Debug)]
#[command(
    long_about = "Queue one unassigned Ready host for its configured NIC firmware. Core must enable NIC firmware updates. The request does not override selected profiles or bypass platform qualification, the update-manager timer, or its shared host limit. Collecting missing inventory and read-only preflight does not reserve the host; ordinary allocation eligibility still applies. Allocation can withdraw a pending request. Repeating a pending request preserves it while updates remain enabled and the host remains eligible; a request cannot cancel or retarget maintenance that has started.\n\nThe response shows the saved request, not completion. Use status to follow progress. An unknown host or ineligible host fails. A timeout does not prove rejection: read status before retrying. Put --format ascii-table, csv, json, or yaml and --output PATH before firmware. Output defaults to stdout; --output creates a new file before the request, even if the request fails.",
    after_long_help = "\
EXAMPLES:

Request the configured firmware on an idle host:
    $ nico-admin-cli firmware nic update request \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

Save the accepted request and its initial status as JSON:
    $ nico-admin-cli --format json --output ./nic-update.json firmware nic update request \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

"
)]
pub(crate) struct Args {
    #[arg(
        value_name = "HOST",
        help = "Stable or predicted host machine ID, not a DPU ID"
    )]
    host: HostMachineId,
}

impl Run for Args {
    async fn run(self, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
        let status = ctx.api_client.0.request_nic_firmware_update(RequestNicFirmwareUpdateRequest {
            machine_id: Some(self.host.into()),
        }).await.wrap_err_with(|| format!("while attempting to request NIC firmware for {}; read firmware nic update status before retrying an uncertain response", self.host))?;
        super::output::write_status(status, self.host, ctx).await.wrap_err_with(|| {
            format!("core accepted the NIC firmware request for {}, but its status could not be displayed; use firmware nic update status", self.host)
        })?;
        Ok(())
    }
}
