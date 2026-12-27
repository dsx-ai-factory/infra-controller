// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Prepare Ready requests without reserving maintenance capacity.

use std::time::Duration;

use db::DbSessionGuard;
use model::machine::LoadSnapshotOptions;
use model::machine::nic_firmware::idle::{NicFirmwareIdleUpdate, idle_update_wait_reason};
use model::machine::nic_firmware::initial::NicFirmwarePreparation;

use super::*;

// Bound pending lookup and each candidate's checkout, reads and commit without
// imposing a fleet-size limit. A shared timeout defers idle work for this pass.
const CANDIDATE_READ_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const WAITING_FOR_CAPACITY: &str = "waiting for machine update capacity";

/// Either PostgreSQL timer can expire while reading the shared catalog.
/// Host and attached-DPU locks are acquired without waiting before preparation.
/// Connection and lease failures must retain their error semantics.
///
/// # Arguments
/// * `error` - Failure from pending lookup, a candidate read or preparation transaction.
fn shared_read_deferred(error: &db::DatabaseError) -> bool {
    error.is_lock_not_available()
        || matches!(error, db::DatabaseError::Sqlx(error)
        if error.source.as_database_error().and_then(|error| error.code()).as_deref()
            == Some("57014"))
}

impl MachineUpdateManager {
    /// Refresh pending requests and identify Ready hosts with outdated firmware.
    /// A shared read timeout returns `None` to defer idle admission while existing
    /// lifecycle work and metrics can continue. Other failures propagate.
    ///
    /// # Arguments
    /// * `work_lock` - Manager lease retained by each preflight transaction.
    /// * `snapshots` - Ready candidates; saved pending hosts are also rechecked for withdrawal.
    /// * `occupied_at_limit` - Hosts already occupying slots when the site budget is full.
    pub(in crate::machine_update_manager) async fn prepare_idle_nic_updates(
        &self,
        work_lock: &WorkLock,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
        occupied_at_limit: Option<&HashSet<HostMachineId>>,
    ) -> CarbideResult<Option<Vec<IdleCandidate>>> {
        let pending = tokio::time::timeout(CANDIDATE_READ_TIMEOUT, async {
            let mut session = DbSessionGuard::acquire(&self.database_connection).await?;
            let mut reader = session
                .begin_read_only_snapshot(CANDIDATE_READ_TIMEOUT)
                .await?;
            let hosts = db::nic_firmware::idle::pending_hosts(&mut reader).await?;
            reader.commit().await?;
            session.return_to_pool();
            Ok::<_, db::DatabaseError>(hosts)
        })
        .await;
        let mut hosts = match pending {
            Ok(Ok(hosts)) => hosts,
            Err(error) => {
                tracing::warn!(%error, "Deferring idle NIC updates after pending request read deadline");
                return Ok(None);
            }
            Ok(Err(error)) if shared_read_deferred(&error) => {
                tracing::warn!(%error, "Deferring idle NIC updates after pending request query timeout");
                return Ok(None);
            }
            Ok(Err(error)) => return Err(error.into()),
        };
        for (id, snapshot) in snapshots {
            if hosts.contains(id)
                || snapshot.is_usable_as_instance(false).is_err()
                || snapshot.host_snapshot.reset_requested.is_some()
                || idle_update_wait_reason(
                    snapshot,
                    self.config.bom_validation.enabled,
                    self.config.power_manager_options.enabled,
                    self.config.dpf.enabled,
                )
                .is_some()
            {
                continue;
            }
            // Most Ready hosts have no selected change. Avoid a fenced write
            // transaction and host locks until retained evidence identifies work.
            let needs_update = tokio::time::timeout(CANDIDATE_READ_TIMEOUT, async {
                let mut session = DbSessionGuard::acquire(&self.database_connection).await?;
                let mut reader = session
                    .begin_read_only_snapshot(CANDIDATE_READ_TIMEOUT)
                    .await?;
                let needs_update =
                    initial::needs_update(&mut reader, &snapshot.host_snapshot).await?;
                reader.commit().await?;
                session.return_to_pool();
                Ok::<_, db::DatabaseError>(needs_update)
            })
            .await;
            match needs_update {
                Ok(Ok(true)) => {
                    hosts.insert(*id);
                }
                Ok(Ok(false)) => {}
                Err(error) => {
                    tracing::warn!(machine_id = %id, %error, "Deferring idle NIC updates after candidate read deadline");
                    return Ok(None);
                }
                Ok(Err(error)) if shared_read_deferred(&error) => {
                    tracing::warn!(machine_id = %id, %error, "Deferring idle NIC updates after shared catalog timeout");
                    return Ok(None);
                }
                // Retry candidate-local failures; shared timeouts were handled
                // above, and connection failures must still abort the pass.
                Ok(Err(error)) if retry_candidate(&error) => {
                    tracing::warn!(machine_id = %id, %error, "Deferring idle NIC firmware candidate check");
                }
                Ok(Err(error)) => return Err(error.into()),
            }
        }
        let mut hosts: Vec<_> = hosts.into_iter().collect();
        hosts.sort_unstable();
        let legacy_pairs = self.config.legacy_supernic_firmware_pairs();
        let mut prepared = Vec::new();
        for id in hosts {
            let mut txn = update_transaction(&self.database_connection, work_lock).await?;
            let result = self
                .prepare_idle_candidate(
                    &mut txn,
                    id,
                    &legacy_pairs,
                    occupied_at_limit.is_some_and(|occupied| !occupied.contains(&id)),
                )
                .await;
            match result {
                Ok(candidate) => {
                    txn.commit().await?;
                    prepared.extend(candidate);
                }
                Err(error) if retry_candidate(&error) => {
                    txn.rollback().await?;
                    // Local dependency locks return a skipped candidate without
                    // waiting. Do not repeat a shared table/catalog timeout for
                    // every saved request, including a shorter lock_timeout.
                    if shared_read_deferred(&error) {
                        tracing::warn!(machine_id = %id, %error, "Deferring idle NIC updates after preparation query timeout");
                        return Ok(None);
                    }
                    tracing::warn!(machine_id = %id, %error, "Deferring idle NIC firmware preparation");
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some(prepared))
    }

    /// Hold History then Machine while changing preflight. Its Ready version
    /// correlates Scout's read-only replies without creating another token.
    /// Only completed update preflight returns a reservation candidate.
    ///
    /// # Arguments
    /// * `txn` - Manager transaction; this helper acquires the host locks without waiting.
    /// * `id` - Host to prepare, reassess or withdraw before reserving capacity.
    /// * `legacy_pairs` - Part-number/PSID pairs excluded from generic updates.
    /// * `waiting_for_capacity` - The host has no slot and the manager's budget is full.
    async fn prepare_idle_candidate(
        &self,
        txn: &mut db::Transaction<'_>,
        id: HostMachineId,
        legacy_pairs: &[(String, String)],
        waiting_for_capacity: bool,
    ) -> db::DatabaseResult<Option<IdleCandidate>> {
        initial::lock_catalog_for_read(txn).await?;
        if !db::machine::try_lock_machine_state_history(txn.as_mut(), &id.into()).await?
            || !db::machine::try_lock_by_id_for_update(txn.as_mut(), &id.into()).await?
        {
            return Ok(None);
        }
        let before = db::nic_firmware::baseline::find(&mut *txn, id)
            .await?
            .and_then(|baseline| baseline.idle_update);
        if matches!(before, Some(NicFirmwareIdleUpdate::Started)) {
            return Ok(None);
        }
        // A DPU can accept maintenance or change its inventory independently of
        // the host row. Power policy has a separate writer too. Only a snapshot
        // read after both locks can authorize preflight or a Ready revision.
        let dependencies_ready = db::machine::try_lock_nic_firmware_dependencies(txn, &id).await?
            && (!self.config.power_manager_options.enabled
                || db::power_options::try_lock_for_read(&id, txn).await?);
        let Some(snapshot) = db::managed_host::load_snapshot(
            txn,
            &id.into(),
            LoadSnapshotOptions {
                include_history: false,
                // Allocation can commit while the controller still reports Ready.
                include_instance_data: true,
                host_health_config: self.host_health,
            },
        )
        .await?
        else {
            return Ok(None);
        };
        let host = &snapshot.host_snapshot;
        // Allocation or retirement ends this idle request. A controller that
        // already left Ready owns its version; withdrawal only clears the record.
        if matches!(
            snapshot.managed_state,
            ManagedHostState::Assigned { .. }
                | ManagedHostState::ForceDeletion
                | ManagedHostState::Decommissioning { .. }
                | ManagedHostState::Reset { .. }
        ) || snapshot.instance.is_some()
            || host.reset_requested.is_some()
            || host.decommission_requested
            || host.force_delete_requires_admin_ack.is_some()
        {
            if before.is_some() {
                // A reply cannot recreate removed preparation. Keep the lifecycle
                // revision intact so withdrawal cannot consume a pending SKU check.
                db::nic_firmware::baseline::update(txn, id, |baseline| baseline.idle_update = None)
                    .await?;
            }
            return Ok(None);
        }
        // Ordinary DPU, boot or maintenance work may temporarily leave Ready.
        // Preserve unreserved intent, but collect no NIC evidence in that state.
        if snapshot.managed_state != ManagedHostState::Ready || !dependencies_ready {
            return Ok(None);
        }
        if let Some(reason) =
            crate::nic_firmware::locked_idle_wait_reason(txn, &snapshot, &self.config).await?
        {
            if let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &before {
                record_deferral(txn, host, preparation.requested_at, reason).await?;
            }
            return Ok(None);
        }
        if let Err(reason) = snapshot.is_usable_as_instance(false) {
            if let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &before {
                record_deferral(
                    txn,
                    host,
                    preparation.requested_at,
                    &format!("waiting for idle NIC update eligibility: {reason}"),
                )
                .await?;
            }
            return Ok(None);
        }
        let (mut preparation, scout) = match &before {
            Some(NicFirmwareIdleUpdate::Pending { preparation, scout }) => {
                (preparation.clone(), *scout)
            }
            _ => {
                // Retained inventory is only a candidate filter. A new request
                // requires a new Scout collection before it can reserve work.
                if !initial::needs_update(txn, host).await? {
                    return Ok(None);
                }
                let requested_at = db::machine::database_now(txn.as_mut()).await?;
                (
                    NicFirmwarePreparation {
                        requested_at,
                        retry_inventory_after: None,
                        preflight_inventory_received_at: None,
                        diagnostic: None,
                        targets: Vec::new(),
                        observed_dispatch: None,
                    },
                    None,
                )
            }
        };
        let result = initial::assess(
            txn,
            host,
            &mut preparation,
            self.config.firmware_global.nic_firmware_delivery_mode,
            self.config.machine_state_controller.scout_reporting_timeout,
            |selected, targets| {
                self.config.firmware_global.initial_nic_firmware_options(
                    host,
                    selected.iter().map(|card| &card.resolution.entry.firmware),
                    targets,
                    legacy_pairs,
                )
            },
        )
        .await?;
        let admissible = matches!(result, initial::Check::Update { .. });
        // Preflight and admission must agree on a known full budget. Clearing
        // this wait here would rewrite the host twice on every full pass.
        if admissible && waiting_for_capacity {
            preparation.diagnostic = Some(WAITING_FOR_CAPACITY.into());
        }
        let requested_at = preparation.requested_at;
        let after = match result {
            // Reuse the same current-evidence refresh as lifecycle checks. This
            // preserves historical aliases and unresolved writes independently.
            initial::Check::Current(current) => {
                db::nic_firmware::baseline::update(txn, id, |baseline| {
                    baseline.remember_current(current);
                })
                .await?;
                None
            }
            initial::Check::Waiting
            | initial::Check::PolicyBlocked
            | initial::Check::Update { .. } => {
                Some(NicFirmwareIdleUpdate::Pending { preparation, scout })
            }
        };
        let mut host = host.clone();
        if before != after {
            // A diagnostic change does not change the evidence Scout is answering.
            // Only a material preflight change invalidates its Ready revision.
            let mut previous = before.clone();
            if let (
                Some(NicFirmwareIdleUpdate::Pending {
                    preparation: previous,
                    ..
                }),
                Some(NicFirmwareIdleUpdate::Pending {
                    preparation: current,
                    ..
                }),
            ) = (&mut previous, &after)
            {
                previous.diagnostic = current.diagnostic.clone();
                if previous.targets.is_empty() && current.targets.is_empty() {
                    // With no lockdown read outstanding, inventory freshness
                    // uses its timestamps alone. Save them without resetting
                    // the host and DPU Ready history on every rejected report.
                    previous.retry_inventory_after = current.retry_inventory_after;
                    previous.preflight_inventory_received_at =
                        current.preflight_inventory_received_at;
                }
            }
            let evidence_changed = previous != after;
            db::nic_firmware::baseline::update(txn, id, |baseline| baseline.idle_update = after)
                .await?;
            if evidence_changed {
                let version = host.state.version.increment();
                if let db::ConditionalWrite::NotApplied(_) =
                    db::machine::try_update_controller_state(
                        txn.as_mut(),
                        &id,
                        host.state.version,
                        version,
                        &ManagedHostState::Ready,
                    )
                    .await?
                {
                    return Err(db::DatabaseError::ConcurrentModificationError(
                        "machine",
                        host.state.version.to_string(),
                    ));
                }
                host.state.version = version;
            }
        }
        Ok((admissible && !waiting_for_capacity).then_some(IdleCandidate { host, requested_at }))
    }
}

/// Save an observed wait without recreating a request or invalidating Scout replies.
/// A busy or changed host is left for the next manager pass.
///
/// # Arguments
/// * `txn` - Manager transaction; History then Machine are locked without waiting.
/// * `observed` - Ready revision that produced this deferral.
/// * `requested_at` - Original request time, checked against the retained Pending record.
/// * `diagnostic` - Wait reason to save in Pending alongside its preparation evidence.
pub(super) async fn record_deferral(
    txn: &mut db::Transaction<'_>,
    observed: &HostMachine,
    requested_at: chrono::DateTime<chrono::Utc>,
    diagnostic: &str,
) -> db::DatabaseResult<()> {
    let id = observed.id;
    if !db::machine::try_lock_machine_state_history(txn.as_mut(), &id.into()).await?
        || !db::nic_firmware::idle::try_lock_ready_revision(txn, id, observed.state.version).await?
    {
        return Ok(());
    }
    db::nic_firmware::baseline::update(txn, id, |baseline| {
        if let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut baseline.idle_update
            && preparation.requested_at == requested_at
        {
            preparation.diagnostic = Some(diagnostic.into());
        }
    })
    .await
}
