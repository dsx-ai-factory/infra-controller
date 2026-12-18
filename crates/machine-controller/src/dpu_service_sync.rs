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

//! Releasing the DPF maintenance hold that parks a host's DPUs while a changed
//! DPUDeployment-owned DPUService revision waits to roll out.
//!
//! Shared by the two callers that can decide to lift a hold: the `Ready` state
//! handler, which does it on carbide's own initiative for idle hosts, and the
//! admin API, which does it for a host an operator has named. They differ in
//! which hosts they are willing to consider, not in what "safe to release" means
//! -- so the decision lives here once and the gates stay with the callers.

use carbide_dpf::DpfError;
use carbide_dpf::sdk::{dpu_cr_name, dpu_node_cr_name};
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{DpuMachineId, HostMachineId};
use eyre::{WrapErr, eyre};
use model::machine::{DpuMachine, HostMachine};
use model::machine_pending_action::{MachinePendingActionActor, MachinePendingActionKind};
use sqlx::PgPool;
use uuid::Uuid;

use crate::dpf::DpfOperations;

/// What to do when the host turns out to be assigned.
///
/// Checked fresh immediately before the release rather than by the caller, for
/// the reasons in [`release_hold_if_dpus_are_current`].
pub enum TenantPolicy {
    /// Refuse to release an assigned host.
    ///
    /// The automatic sweep and the operator's bulk path both use this: neither
    /// has consent to disrupt whichever tenant happens to be on the host.
    RefuseIfAssigned,
    /// Release even though the host is assigned, but only to this instance.
    ///
    /// An operator naming a tenant's instance is the acknowledgement that the
    /// tenant will be disrupted. The consent is for *that* instance, so this is
    /// deliberately not a bypass: if the host has since been reallocated, the
    /// new tenant never consented and the release is refused.
    AllowNamedInstance(InstanceId),
}

/// Why a release did or did not happen.
///
/// Every decision is a value rather than a log line, because the admin API
/// answers a caller synchronously and has to say which of these happened. The
/// state handler logs off the same values.
#[derive(Debug)]
pub enum ReleaseOutcome {
    /// No outstanding action remains to release.
    NotPending,
    /// The hold was lifted and the pending action completed.
    Released,
    /// A DPU still differs from its DPUDeployment, so its OS is about to be
    /// replaced. Retrying achieves nothing until it has been reprovisioned.
    DeferredDpuOutdated { dpu: DpuMachineId },
    /// A DPU could not be evaluated at all. Unlike an outdated DPU this is worth
    /// retrying, since it usually means Kubernetes was unreachable.
    DeferredUnknown { dpu: DpuMachineId, reason: String },
    /// The host is assigned and the policy did not permit disrupting it.
    DeferredHostAssigned { instance: InstanceId },
    /// The attempt failed part-way. Retryable.
    Failed { reason: String },
}

/// Lifts `host`'s DPF maintenance hold, once every one of its DPUs is confirmed
/// to match its owning DPUDeployment, and completes the pending action.
///
/// The caller is responsible for every gate that decides *whether* to call
/// this at all: the site's `dpu_service_sync_enabled` switch, `used_for_ingestion`,
/// checking for pending work before loading a snapshot, and any requirement on
/// the host's [`ManagedHostState`]. The state handler only calls this from
/// the `Ready` arm, while the admin API calls it regardless of state, which is
/// what lets an operator rescue a host that can never reach `Ready` on its own.
/// Both must retain a hold while idle NIC maintenance has reserved its host.
///
/// [`ManagedHostState`]: model::machine::ManagedHostState
pub async fn release_hold_if_dpus_are_current(
    dpf_sdk: &dyn DpfOperations,
    db_pool: &PgPool,
    host: &HostMachine,
    dpus: &[DpuMachine],
    tenant_policy: TenantPolicy,
    actor: MachinePendingActionActor,
) -> ReleaseOutcome {
    let result = try_release_hold(dpf_sdk, db_pool, host, dpus, tenant_policy, actor).await;
    result.unwrap_or_else(|error| ReleaseOutcome::Failed {
        reason: format!("{error:#}"),
    })
}

/// Keep the hold observed before the currency checks and recheck host ownership
/// after those Kubernetes reads. A rearmed hold requires a fresh decision.
async fn try_release_hold(
    dpf_sdk: &dyn DpfOperations,
    db_pool: &PgPool,
    host: &HostMachine,
    dpus: &[DpuMachine],
    tenant_policy: TenantPolicy,
    actor: MachinePendingActionActor,
) -> eyre::Result<ReleaseOutcome> {
    let node_id = host
        .dpf_id()
        .ok_or_else(|| eyre!("host has no BMC MAC, so its DPF node cannot be identified"))?;
    let node_name = dpu_node_cr_name(&node_id);
    eyre::ensure!(
        !dpus.is_empty(),
        "host has no DPU snapshots, so its DPUs cannot be checked for currency"
    );

    let Some(attempt) = claim_pending_sync(db_pool, &host.id).await? else {
        return Ok(ReleaseOutcome::NotPending);
    };
    let held = dpf_sdk
        .observe_maintenance_hold(&node_name)
        .await
        .wrap_err("could not observe the DPF maintenance hold")?;
    // The hold is per node, so every DPU on the host must be current before it is
    // safe to lift.
    for dpu in dpus {
        let Some(device_id) = dpu.dpf_id() else {
            return Ok(ReleaseOutcome::DeferredUnknown {
                dpu: dpu.id,
                reason: "DPU has no BMC MAC, so its DPU CR cannot be identified".to_string(),
            });
        };

        // `is_dpu_outdated` folds a comparison it could not make into `true`, so
        // an unevaluable DPU reports as outdated rather than unknown here. Both
        // decline, so the invariant holds either way; only the advice to the
        // operator is coarser than it could be.
        match dpf_sdk
            .is_dpu_outdated(&dpu_cr_name(&device_id, &node_id))
            .await
        {
            Ok(false) => {}
            Ok(true) => return Ok(ReleaseOutcome::DeferredDpuOutdated { dpu: dpu.id }),
            Err(error) => {
                return Ok(ReleaseOutcome::DeferredUnknown {
                    dpu: dpu.id,
                    reason: error.to_string(),
                });
            }
        }
    }

    let Some(ownership) =
        db::machine_pending_action::dpu_service_sync_release(db_pool, &host.id, attempt).await?
    else {
        return changed_claim_outcome(db_pool, &host.id).await;
    };
    eyre::ensure!(
        !ownership.idle_nic_update_started,
        "host reserved for an idle NIC firmware update, retry when the host becomes ready"
    );
    if let Some(instance) = ownership.instance
        && !matches!(tenant_policy, TenantPolicy::AllowNamedInstance(named) if named == instance)
    {
        return Ok(ReleaseOutcome::DeferredHostAssigned { instance });
    }
    if let Some(held) = held {
        dpf_sdk
            .release_observed_maintenance_hold(&node_name, &held)
            .await
            .wrap_err("failed to release the observed DPF maintenance hold")?;
    }
    if db::machine_pending_action::complete_dpu_service_sync(
        &mut *db_pool.acquire().await?,
        &host.id,
        attempt,
        actor,
    )
    .await
    .wrap_err("could not record the DPF hold release as completed")?
    {
        Ok(ReleaseOutcome::Released)
    } else {
        changed_claim_outcome(db_pool, &host.id).await
    }
}

/// A concurrent release can finish before this caller receives its PATCH
/// response. Only an outstanding replacement needs another attempt.
async fn changed_claim_outcome(
    db_pool: &PgPool,
    host: &HostMachineId,
) -> eyre::Result<ReleaseOutcome> {
    let outstanding = db::machine_pending_action::is_outstanding(
        db_pool,
        host,
        MachinePendingActionKind::DpuServiceSync,
    )
    .await?;
    eyre::ensure!(
        !outstanding,
        "retry DPU service sync because the pending request changed"
    );
    Ok(ReleaseOutcome::NotPending)
}

/// Release the provisioning hold and retire any matching service notification.
/// Without a pending action, provisioning still releases its own observed hold.
///
/// # Arguments
/// * `dpf_sdk` - DPF client that reads and conditionally releases the maintenance object.
/// * `db_pool` - Pool for short claim and completion statements.
/// * `host` - Host under the provisioning controller's queue claim.
/// * `node_name` - DPF node whose hold permits provisioning to continue.
pub(crate) async fn release_provisioning_hold(
    dpf_sdk: &dyn DpfOperations,
    db_pool: &PgPool,
    host: &HostMachineId,
    node_name: &str,
) -> Result<(), DpfError> {
    // The controller queue claim authorizes provisioning to release its own
    // hold, including during recovery from an idle NIC update. A notification
    // claim only identifies which work this release can retire.
    let attempt = match claim_pending_sync(db_pool, host).await {
        Ok(attempt) => attempt,
        Err(error) => {
            tracing::warn!(machine_id = %host, error = %format_args!("{error:#}"), "Could not claim the pending DPU service sync before releasing the provisioning hold");
            None
        }
    };
    dpf_sdk.release_maintenance_hold(node_name).await?;
    if let Some(attempt) = attempt
        && let Err(error) =
            db::machine_pending_action::try_complete_provisioning_sync(db_pool, host, attempt).await
    {
        tracing::warn!(machine_id = %host, error = %format_args!("{error:#}"), "Could not retire the pending DPU service sync after releasing the provisioning hold");
    }
    Ok(())
}

/// Commit the claim before observing Kubernetes. The pool connection is
/// returned before either release path begins external work.
async fn claim_pending_sync(db_pool: &PgPool, host: &HostMachineId) -> eyre::Result<Option<Uuid>> {
    db::machine_pending_action::claim_dpu_service_sync(&mut *db_pool.acquire().await?, host)
        .await
        .wrap_err("could not claim the pending DPU service sync")
}
