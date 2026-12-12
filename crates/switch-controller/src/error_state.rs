/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Handler for SwitchControllerState::Error.

use carbide_uuid::switch::SwitchId;
use db::{TransactionVending as _, switch as db_switch};
use model::switch::{Switch, SwitchControllerState, SwitchMaintenanceOperation};
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::configuring::configure_certificate_start;
use crate::context::SwitchStateHandlerContextObjects;

/// Handles the Error state for a switch.
///
/// Deletion takes precedence over a pending maintenance request so a stale
/// request cannot block deletion.
pub async fn handle_error(
    switch_id: &SwitchId,
    state: &mut Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    tracing::info!(
        switch_id = %switch_id,
        "Switch is in error state",
    );
    if state.is_marked_as_deleted() {
        return Ok(StateHandlerOutcome::transition(
            SwitchControllerState::Deleting,
        ));
    }

    // Certificate bring-up gave up: re-run it, so ingestion goes on to NVOS
    // password rotation and validation rather than straight to Ready.
    if let Some(req) = state.switch_maintenance_requested.as_ref()
        && matches!(
            state.controller_state.value,
            SwitchControllerState::Error {
                resume_bring_up: true,
                ..
            }
        )
        && req.operation == SwitchMaintenanceOperation::ReconfigureCertificate
    {
        tracing::info!(
            initiator = %req.initiator,
            "ReconfigureCertificate requested from Error; resuming switch bring-up"
        );
        let mut txn = ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        // A stale request must not restart bring-up; retry on fresh state.
        if let db::ConditionalWrite::NotApplied(reason) =
            db_switch::clear_switch_maintenance_requested(&mut txn, *switch_id, req).await?
        {
            tracing::debug!(%switch_id, ?reason, "Maintenance request is no longer pending");
            return Err(StateHandlerError::IterationInvalidated {
                source_ref: std::panic::Location::caller(),
            });
        }
        return Ok(
            StateHandlerOutcome::transition(configure_certificate_start(true)).with_txn(txn),
        );
    }

    if let Some(req) = state.switch_maintenance_requested.as_ref() {
        tracing::info!(
            operation = ?req.operation,
            initiator = %req.initiator,
            "Switch maintenance requested from Error; transitioning to Maintenance"
        );
        return Ok(StateHandlerOutcome::transition(
            SwitchControllerState::maintenance_for_request(req.clone()),
        ));
    }

    Ok(StateHandlerOutcome::do_nothing())
}
