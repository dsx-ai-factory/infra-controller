// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod output;
mod request;
mod status;

use clap::Parser;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
#[command(
    about = "Request or inspect a configured NIC firmware update on one idle host",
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
    #[command(about = "Show pending work, per-card progress and previously verified firmware")]
    Status(status::Args),
}
