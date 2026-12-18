/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
use sqlx::PgConnection;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::NvLinkDomainStateHandlerContext;

/// Removes the Domain once any maintenance it ran has been withdrawn.
pub(crate) async fn handle_deleting(
    txn: &mut PgConnection,
    state: &mut NvLinkDomainSnapshot,
    _ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
    db::nvlink_domain::lifecycle::delete_marked(txn, &state.domain.id).await?;
    Ok(StateHandlerOutcome::deleted())
}
