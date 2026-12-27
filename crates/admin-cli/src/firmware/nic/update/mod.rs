// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod output;
mod request;
mod status;

use std::time::Duration;

use clap::Parser;
use rpc::forge::NicFirmwareUpdateStatus;
use tonic::Status;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
#[command(
    long_about = "\
Request or inspect a host's idle NIC firmware update. FORGE_CLIENT_REQUEST_TIMEOUT_SECS limits \
how long the CLI waits for the complete RPC response. Set it to a positive whole number of \
seconds. The CLI uses 300 seconds if the variable is unset, zero, or invalid. Core separately \
allows five seconds for database checkout, lock waits, and transaction completion together.",
    after_long_help = "\
EXAMPLES:

Queue the host's configured NIC firmware:
    $ nico-admin-cli firmware nic update request \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

Read saved progress and blockers:
    $ nico-admin-cli firmware nic update status \
    fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

"
)]
pub(crate) enum Cmd {
    #[command(about = "Queue an idle host for its configured NIC firmware")]
    Request(request::Args),
    #[command(about = "Show the saved idle request, host state and firmware operation")]
    Status(status::Args),
}

/// Bound one unary call through its response trailers. Core may already have
/// saved a request when the client stops waiting for its acknowledgement.
async fn wait_for_response(
    timeout: Duration,
    call: impl Future<Output = Result<NicFirmwareUpdateStatus, Status>>,
) -> Result<NicFirmwareUpdateStatus, Status> {
    tokio::time::timeout(timeout, call).await.map_err(|_| {
        Status::deadline_exceeded(format!("NIC update RPC timed out after {timeout:?}"))
    })?
}
