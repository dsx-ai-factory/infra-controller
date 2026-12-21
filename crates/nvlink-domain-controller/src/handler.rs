/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::nvlink::NvLinkDomainId;
use db::TransactionVending as _;
use model::nvlink_domain::{NvLinkDomainSnapshot, NvLinkDomainState};
use model::rack::RackMaintenanceState;
use sqlx::PgConnection;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandler, StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::NvLinkDomainStateHandlerContext;
use crate::created::handle_created;
use crate::deleting::handle_deleting;
use crate::discovering::handle_discovering;
use crate::error_state::handle_error;
use crate::firmware::handle_firmware_upgrade;
use crate::firmware_consistency::observe as observe_firmware_consistency;
use crate::maintenance::handle_maintenance;
use crate::nmx::handle_configure_nmx_cluster;
use crate::nvos::handle_nvos_update;
use crate::ready::handle_ready;
use crate::termination::{finish_request, terminate, withdraw};
use crate::validating::handle_validating;

/// Reconciles deletion intent while retaining lifecycle state for phase-specific handlers.
#[derive(Debug, Default)]
pub struct NvLinkDomainStateHandler;

impl NvLinkDomainStateHandler {
    async fn next_outcome(
        txn: &mut PgConnection,
        state: &mut NvLinkDomainSnapshot,
        controller_state: &NvLinkDomainState,
        ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
    ) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
        if state.deleted.is_some() && !matches!(controller_state, NvLinkDomainState::Deleting) {
            if db::nvlink_domain::lifecycle::delete_pre_hardware(txn, &state.domain.id).await? {
                return Ok(StateHandlerOutcome::deleted());
            }
            if let NvLinkDomainState::Maintenance { maintenance_state } = controller_state {
                withdraw(txn, state, maintenance_state).await?;
            }
            return Ok(StateHandlerOutcome::transition(NvLinkDomainState::Deleting));
        }
        match controller_state {
            NvLinkDomainState::Created => handle_created(txn, state, ctx).await,
            NvLinkDomainState::Discovering => handle_discovering(txn, state, ctx).await,
            NvLinkDomainState::Maintenance { maintenance_state } => {
                handle_maintenance(txn, state, maintenance_state, ctx).await
            }
            NvLinkDomainState::Validating { validating_state } => {
                handle_validating(txn, state, validating_state, ctx).await
            }
            NvLinkDomainState::Ready => handle_ready(txn, state, ctx).await,
            NvLinkDomainState::Error { cause } => handle_error(txn, state, cause, ctx).await,
            NvLinkDomainState::Deleting => handle_deleting(txn, state, ctx).await,
        }
    }
}

impl NvLinkDomainStateHandler {
    async fn run(
        state: &mut NvLinkDomainSnapshot,
        controller_state: &NvLinkDomainState,
        ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
    ) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
        if state.deleted.is_none()
            && let NvLinkDomainState::Maintenance { maintenance_state } = controller_state
        {
            if state.config.maintenance_termination_requested {
                let mut txn = ctx.services.db_pool.txn_begin().await?;
                db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, state)
                    .await?
                    .check_applied()?;
                return Ok(terminate(&mut txn, state, maintenance_state)
                    .await?
                    .with_txn(txn));
            }
            // Firmware, NVOS and NMX-C steps call the backend, which must not
            // run while the Domain row is locked; they lock it before persisting.
            match maintenance_state {
                RackMaintenanceState::FirmwareUpgrade {
                    rack_firmware_upgrade,
                } => return handle_firmware_upgrade(state, rack_firmware_upgrade, ctx).await,
                RackMaintenanceState::NVOSUpdate { nvos_update } => {
                    return handle_nvos_update(state, nvos_update, ctx).await;
                }
                RackMaintenanceState::ConfigureNmxCluster {
                    configure_nmx_cluster,
                } => return handle_configure_nmx_cluster(state, configure_nmx_cluster, ctx).await,
                _ => {}
            }
        }
        if state.deleted.is_none() && matches!(controller_state, NvLinkDomainState::Ready) {
            // The check reads switch inventory from the backend, so it runs
            // before the Domain row is locked and never fails the iteration.
            observe_firmware_consistency(state, ctx.services).await;
        }
        let mut txn = ctx.services.db_pool.txn_begin().await?;
        db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, state)
            .await?
            .check_applied()?;
        // Phase handlers run with the domain row locked.
        // External I/O must run outside this transaction.
        Ok(Self::next_outcome(&mut txn, state, controller_state, ctx)
            .await?
            .with_txn(txn))
    }
}

#[async_trait::async_trait]
impl StateHandler for NvLinkDomainStateHandler {
    type ObjectId = NvLinkDomainId;
    type State = NvLinkDomainSnapshot;
    type ControllerState = NvLinkDomainState;
    type ContextObjects = NvLinkDomainStateHandlerContext;

    async fn handle_object_state(
        &self,
        _id: &NvLinkDomainId,
        state: &mut NvLinkDomainSnapshot,
        controller_state: &NvLinkDomainState,
        ctx: &mut StateHandlerContext<Self::ContextObjects>,
    ) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
        let outcome = Self::run(state, controller_state, ctx).await?;
        finish_request(state, controller_state, outcome, ctx.services).await
    }
}
