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

//! State Handler implementation for Racks.

use carbide_rack_controller::context::RackStateHandlerContextObjects;
use carbide_rack_controller::created::handle_created;
use carbide_rack_controller::deleting::handle_deleting;
use carbide_rack_controller::discovering::handle_discovering;
use carbide_rack_controller::error_state::handle_error;
use carbide_rack_controller::ready::handle_ready;
use carbide_uuid::rack::RackId;
use db::TransactionVending as _;
use model::rack::{Rack, RackState, derive_rack_aggregate_health};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{
    StateHandler, StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate as carbide_rack_controller;
use crate::component_inventory::{COMPONENT_INVENTORY_HEALTH_SOURCE, RackComponentCounts};
use crate::resolve_capabilities;
use crate::write_ops::{
    PersistRackComponentHealth, PersistRackHealthHistory, RemoveRackComponentHealth,
};

//------------------------------------------------------------------------------

// STATE HANDLER IMPLEMENTATION

#[derive(Debug, Default, Clone)]
pub struct RackStateHandler {}

impl RackStateHandler {
    fn record_health(
        &self,
        state: &Rack,
        ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    ) {
        let aggregate_health = derive_rack_aggregate_health(&state.health_reports);
        self.record_metrics(state, &aggregate_health, ctx);
        self.record_health_history(state, &aggregate_health, ctx);
    }

    fn reconcile_component_health(
        &self,
        state: &mut Rack,
        capabilities: Option<&model::rack_type::RackCapabilitiesSet>,
        component_counts: RackComponentCounts,
        pending_db_writes: &mut DbWriteBatch,
    ) {
        // An unresolved profile is not evidence that missing components recovered.
        let Some(capabilities) = capabilities else {
            return;
        };
        self.reconcile_health_report(
            state,
            COMPONENT_INVENTORY_HEALTH_SOURCE,
            component_counts.missing_component_report(capabilities),
            pending_db_writes,
        );
    }

    fn reconcile_health_report(
        &self,
        state: &mut Rack,
        source: &'static str,
        mut desired: Option<health_report::HealthReport>,
        pending_db_writes: &mut DbWriteBatch,
    ) {
        let previous = state.health_reports.merges.get(source);

        if let Some(desired) = desired.as_mut() {
            desired.update_in_alert_since(previous);
        }

        match (previous, desired) {
            (Some(_), None) => {
                state.health_reports.merges.remove(source);
                pending_db_writes.push(RemoveRackComponentHealth {
                    rack_id: state.id.clone(),
                    source,
                });
            }
            (Some(previous), Some(desired)) if previous.alerts == desired.alerts => {}
            (_, Some(desired)) => {
                state
                    .health_reports
                    .merges
                    .insert(source.to_string(), desired.clone());
                pending_db_writes.push(PersistRackComponentHealth {
                    rack_id: state.id.clone(),
                    health_report: desired,
                });
            }
            (None, None) => {}
        }
    }

    fn record_metrics(
        &self,
        state: &Rack,
        aggregate_health: &health_report::HealthReport,
        ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    ) {
        ctx.metrics.health.populate(
            state.id.to_string(),
            aggregate_health,
            &state.health_reports,
        );
        ctx.services.per_object_metrics_registry.record(
            "rack",
            state.id.as_ref(),
            &ctx.metrics.health.health_alert_classifications,
            vec![],
        );
    }

    /// Persists a snapshot of the rack's aggregate health so it appears in the
    /// health history timeline. Deduplication of unchanged observations is
    /// handled in the database layer.
    fn record_health_history(
        &self,
        state: &Rack,
        aggregate_health: &health_report::HealthReport,
        ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    ) {
        ctx.pending_db_writes.push(PersistRackHealthHistory {
            rack_id: state.id.clone(),
            health_report: aggregate_health.clone(),
        });
    }

    async fn attempt_state_transition(
        &self,
        id: &RackId,
        state: &mut Rack,
        controller_state: &RackState,
        capabilities: Option<&model::rack_type::RackCapabilitiesSet>,
        component_counts: RackComponentCounts,
        ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    ) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
        let rack_profile_id = state.rack_profile_id.clone();
        let config = state.config.clone();

        match controller_state {
            RackState::Created => handle_created(id, capabilities, component_counts),
            RackState::Discovering => {
                handle_discovering(id, state, rack_profile_id.as_ref(), ctx).await
            }
            // Maintenance and validation run in the rack's NVLink Domain. A rack
            // persisted mid-workflow by an earlier release returns to Ready;
            // device requests it posted are aborted by their controllers.
            RackState::Maintenance { .. } | RackState::Validating { .. } => {
                leave_retired_workflow(id, state, controller_state, ctx).await
            }
            RackState::Ready => handle_ready(id, state, &config, ctx).await,
            RackState::Error {
                cause,
                recovery_policy,
                ..
            } => handle_error(id, state, &config, cause, *recovery_policy, ctx).await,
            RackState::Deleting => handle_deleting().await,
        }
    }
}

/// Returns a rack persisted mid-maintenance or mid-validation to Ready, and
/// drops its maintenance request. The termination latch is consumed first,
/// since it blocks every state change out of Maintenance.
async fn leave_retired_workflow(
    id: &RackId,
    state: &mut Rack,
    controller_state: &RackState,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    tracing::info!(
        rack_id = %id,
        rack_state = %controller_state,
        "Rack maintenance and validation run in the NVLink Domain, transitioning to Ready",
    );
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    if matches!(controller_state, RackState::Maintenance { .. })
        && state.config.maintenance_termination_requested
    {
        state.config = db::rack::consume_maintenance_termination_request(txn.as_mut(), id)
            .await?
            .config;
    }
    if state.config.maintenance_requested.is_some() || state.config.ingestion_in_progress {
        state.config.maintenance_requested = None;
        state.config.ingestion_in_progress = false;
        db::rack::update(txn.as_mut(), id, &state.config).await?;
    }
    Ok(StateHandlerOutcome::transition(RackState::Ready).with_txn(txn))
}

#[async_trait::async_trait]
impl StateHandler for RackStateHandler {
    type ObjectId = RackId;
    type State = Rack;
    type ControllerState = RackState;
    type ContextObjects = RackStateHandlerContextObjects;

    #[tracing::instrument(skip_all, fields(object_id = %id, state = %controller_state))]
    async fn handle_object_state(
        &self,
        id: &Self::ObjectId,
        state: &mut Rack,
        controller_state: &Self::ControllerState,
        ctx: &mut StateHandlerContext<Self::ContextObjects>,
    ) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
        tracing::info!(
            rack_id = %id,
            rack_state = %controller_state,
            "Rack is in state",
        );

        if state.deleted.is_some() {
            self.record_health(state, ctx);
            if matches!(controller_state, RackState::Deleting) {
                return handle_deleting().await;
            }
            tracing::info!(
                rack_id = %id,
                rack_state = %controller_state,
                "Rack is marked as deleted, transitioning to Deleting",
            );
            return Ok(StateHandlerOutcome::transition(RackState::Deleting));
        }

        let capabilities = resolve_capabilities(id, state.rack_profile_id.as_ref(), ctx).cloned();
        let component_counts = RackComponentCounts::load(&ctx.services.db_pool, id).await?;
        let firmware_health =
            crate::firmware_health::load_report(&ctx.services.db_pool, state).await?;
        self.reconcile_health_report(
            state,
            crate::firmware_health::SOURCE,
            firmware_health,
            ctx.pending_db_writes,
        );
        self.reconcile_component_health(
            state,
            capabilities.as_ref(),
            component_counts,
            ctx.pending_db_writes,
        );
        self.record_health(state, ctx);

        self.attempt_state_transition(
            id,
            state,
            controller_state,
            capabilities.as_ref(),
            component_counts,
            ctx,
        )
        .await
    }
}
