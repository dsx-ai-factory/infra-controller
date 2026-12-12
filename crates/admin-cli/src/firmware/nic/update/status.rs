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
    long_about = "Read the saved idle NIC update request, current host state, per-card progress and previously verified firmware without contacting Scout. This works when new updates are disabled. Pending targets can change before reservation; an active operation keeps its frozen targets. Completion removes the request, so NoRequest alone does not prove success: inspect verified_cards and host_state. Historical approvals with unresolved writes cannot establish current firmware.\n\nTables show the operation phase on the host row, or its state when no operation is saved, followed by target and verified-card rows. Target rows show their own receipts and read-only preparation diagnostics. Empty cells mean absent evidence. JSON/YAML returns one object with request attribution and timestamps, host_state, state_reason, diagnostic, operation_id, phase, targets, and verified_cards. Put --format ascii-table (default), csv, json, or yaml and --output PATH before firmware. An unknown host fails. Output defaults to stdout; --output creates a new file before the read, even on failure.",
    after_long_help = "\
EXAMPLES:

Follow a host's NIC firmware update:
    $ nico-admin-cli firmware nic update status \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

Read the complete saved progress as JSON:
    $ nico-admin-cli --format json firmware nic update status \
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
        let status = ctx
            .api_client
            .0
            .get_nic_firmware_update_status(GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(self.host.into()),
            })
            .await
            .wrap_err_with(|| {
                format!(
                    "while attempting to read NIC firmware update status for {}",
                    self.host
                )
            })?;
        super::output::write_status(status, self.host, ctx).await
    }
}
