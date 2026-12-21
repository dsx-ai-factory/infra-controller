/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use eyre::Context;
use rpc::forge::{FirmwareBaselineScope, SetFirmwareBaselineRequest};

use super::super::output::write_mutation_result;
use super::Args;
use crate::cfg::runtime::RuntimeContext;
use crate::errors::CarbideCliResult;

pub(super) async fn set(args: Args, ctx: &mut RuntimeContext) -> CarbideCliResult<()> {
    let (manifest_file, scope, scope_description) = args.into_parts();
    let manifest = std::fs::read_to_string(&manifest_file).wrap_err_with(|| {
        format!(
            "while attempting to read firmware baseline manifest from {}",
            manifest_file.display()
        )
    })?;
    let response = ctx
        .api_client
        .0
        .set_firmware_baseline(SetFirmwareBaselineRequest {
            manifest,
            scope: Some(FirmwareBaselineScope { scope: Some(scope) }),
        })
        .await
        .wrap_err_with(|| {
            format!(
                "while attempting to set firmware baseline from {} for {scope_description}",
                manifest_file.display()
            )
        })?;
    write_mutation_result(response, &manifest_file, &scope_description, ctx).await
}
