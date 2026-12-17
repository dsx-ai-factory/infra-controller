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

//! Handler for RackState::Error.

use carbide_rack_controller::context::RackStateHandlerContextObjects;
use carbide_rack_controller::ready::detect_component_failure;
use carbide_uuid::rack::RackId;
use model::rack::{Rack, RackConfig, RackErrorRecoveryPolicy, RackState};
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate as carbide_rack_controller;

pub async fn handle_error(
    id: &RackId,
    _state: &mut Rack,
    _config: &RackConfig,
    cause: &str,
    _recovery_policy: RackErrorRecoveryPolicy,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    // Maintenance failures belong to the rack's NVLink Domain; a rack left in
    // Error by its former maintenance recovers once its components do.
    let Some(current_cause) = detect_component_failure(id, ctx).await? else {
        tracing::info!(
            rack_id = %id,
            "No terminal component failure remains, transitioning rack from Error back to Ready",
        );
        return Ok(StateHandlerOutcome::transition(RackState::Ready));
    };

    if current_cause != cause {
        return Ok(StateHandlerOutcome::transition(RackState::Error {
            cause: current_cause,
            certificate_failure: None,
            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
        }));
    }

    Ok(StateHandlerOutcome::wait(format!(
        "rack in error state: {}",
        cause
    )))
}
