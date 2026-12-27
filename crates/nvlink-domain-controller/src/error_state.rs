/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::future::{Ready, ready};

use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
use sqlx::PgConnection;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::NvLinkDomainStateHandlerContext;
use crate::maintenance::start_requested_maintenance;

/// A failed Domain stays in Error until an operator requests maintenance.
pub(crate) fn handle_error(
    _txn: &mut PgConnection,
    state: &mut NvLinkDomainSnapshot,
    cause: &str,
    _ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Ready<Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError>> {
    ready(Ok(start_requested_maintenance(state).unwrap_or_else(
        || StateHandlerOutcome::wait(cause.to_owned()),
    )))
}
