/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

mod output;
mod set;

use clap::Parser;

use crate::cfg::dispatch::Dispatch;

#[derive(Parser, Debug, Dispatch)]
#[command(
    long_about = "\
Manage firmware baselines. A baseline is the manifest of one source-of-truth \
(SOT) milestone. It is assigned to a scope: a rack profile, a rack, one \
device, or host machines outside racks with a given vendor and model. When \
determining which baseline applies to a device, the narrowest assignment \
wins. Assigning a baseline does not install firmware.",
    after_long_help = "\
EXAMPLES:

Assign a firmware baseline to a rack profile:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --rack-profile-id NVL72

Assign a firmware baseline to host machines outside racks by vendor and model:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --vendor dell --model \"PowerEdge R760\"

"
)]
pub(crate) enum Cmd {
    #[command(about = "Store a firmware manifest as a baseline and assign it to a scope")]
    Set(set::Args),
}
