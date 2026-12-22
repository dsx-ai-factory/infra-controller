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
use std::collections::{BTreeSet, HashMap, HashSet};
use std::iter::Peekable;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carbide_instrument::Instrumentation;
use carbide_resource_pool::ResourcePoolRegistry;
use carbide_uuid::machine::{DpuMachineId, HostMachineId, MachineId, PredictedHostMachineId};
use carbide_uuid::rack::RackId;
use component_manager::MachineInfoProvider;
use db::machine_interface::MachineInterfaces;
use db::{Transaction, TransactionVending as _};
use futures_util::future::join_all;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use mac_address::MacAddress;
use model::bmc_info::BmcInfo;
use model::expected_machine::{
    DpuLoopbackReservation, ExpectedMachine, ExpectedMachineData, HostDpuPolicy,
};
use model::hardware_info::HardwareInfo;
use model::machine::machine_id::host_id_from_dpu_hardware_info;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    AnyMachine, CURRENT_STATE_MODEL_VERSION, ConfigureAstraState, LoadSnapshotOptions,
    MachineInterfaceSnapshot, ManagedHostState, dpf_based_dpu_provisioning_possible,
};
use model::machine_boot_interface::InterfaceSelectionSource;
use model::machine_interface_address::MachineInterfaceAssociation;
use model::network_segment::NetworkSegmentType;
use model::predicted_machine_interface::NewPredictedMachineInterface;
use model::rack_type::RackProfileConfig;
use model::resource_pool::common::CommonPools;
use model::site_explorer::{
    EndpointExplorationReport, ExploredDpu, ExploredManagedHost, HostPrimaryInterfaceSelection,
};
use sqlx::{PgConnection, PgPool};
use tokio_util::sync::CancellationToken;

use super::Config;
use crate::IdentifiedManagedHost;
use crate::bmc_endpoint_explorer::record_machine_identity;
use crate::boot_interfaces::{NicBootInterfaces, initial_selection_source, zero_dpu_primary_mac};
use crate::dpu_asn::PreparedDpuAsn;
use crate::dpu_loopback::{PreparedDpuLoopback, acquire_admin_admission};
use crate::errors::{SiteExplorerError, SiteExplorerResult};
use crate::explored_endpoint_index::ExploredEndpointIndex;
use crate::machine_interfaces::MachineInterfacesExt;
use crate::managed_host::{ManagedHost, ZeroDpuHostLookup, find_zero_dpu_host};
use crate::metrics::{
    ManagedHostCreationFinished, ManagedHostCreationStage, ManagedHostCreationStageFinished,
    SiteExplorationMetrics, SiteExplorerHostAdminAddressReconcileFailed,
};

mod host_identification;
pub(crate) use host_identification::ConfiguredIngestionCandidate;

/// Creates machines from site-explorer managed-host reports.
pub struct MachineCreator {
    instrumentation: Instrumentation,
    database_connection: PgPool,
    config: Config,
    /// In-flight creations per `create_machines` call: the configured value,
    /// clamped below the admin-lock admission permits.
    creation_concurrency: usize,
    resource_pool_registry: ResourcePoolRegistry,
    pub(super) preparation_cancel_token: CancellationToken,
    common_pools: Arc<CommonPools>,
    rack_profiles: Arc<RackProfileConfig>,
    machine_info_provider: Option<Arc<dyn MachineInfoProvider>>,
    dpf_enabled_at_site: bool,
}

/// Keeps loopback reservations and prepared DPU allocations together so the
/// creation transaction can recheck them under lock.
struct HostDpuResources<'a> {
    existing_host: Option<HostMachineId>,
    reservations: Vec<DpuLoopbackReservation>,
    reservations_by_dpu: HashMap<DpuMachineId, usize>,
    loopbacks: Vec<PreparedDpuLoopback<'a>>,
    asns: Vec<PreparedDpuAsn<'a>>,
}

impl MachineCreator {
    /// Creates a machine creator with an optional machine-information provider.
    /// Events use `instrumentation`; retain its provider while the creator runs.
    /// The registry selects loopback and ASN backends for preparation outside entity
    /// transactions. Direct calls have an uncancelled owner token; Site Explorer
    /// installs its shutdown token before starting production creation work.
    #[allow(clippy::too_many_arguments)] // Creation dependencies and site policy are supplied together.
    pub fn new(
        database_connection: PgPool,
        config: Config,
        resource_pool_registry: ResourcePoolRegistry,
        common_pools: Arc<CommonPools>,
        rack_profiles: Arc<RackProfileConfig>,
        machine_info_provider: Option<Arc<dyn MachineInfoProvider>>,
        dpf_enabled_at_site: bool,
        instrumentation: Instrumentation,
    ) -> Self {
        let creation_concurrency = creation_concurrency(
            config.machine_creation_concurrency,
            db::machine_interface::admin_lock_admission_permits(),
        );
        Self {
            instrumentation,
            database_connection,
            config,
            creation_concurrency,
            resource_pool_registry,
            preparation_cancel_token: CancellationToken::new(),
            common_pools,
            rack_profiles,
            machine_info_provider,
            dpf_enabled_at_site,
        }
    }

    /// Starts creating a new ManagedHost (Host `Machine` and DPU `Machine`
    /// pair) for each ManagedHost that was identified and that doesn't have a
    /// corresponding `Machine` yet. `CreationRun::create_hosts` drives it.
    ///
    /// Hosts whose BMCs are all ingested are left to the independent host reconciler.
    pub(super) fn creation_run<'a>(
        &'a self,
        explored_managed_hosts: &'a mut [IdentifiedManagedHost],
        expected_explored_endpoint_index: &'a ExploredEndpointIndex,
        ingested_bmc_ips: &HashSet<IpAddr>,
    ) -> CreationRun<'a> {
        let mut skipped_existing_hosts = 0usize;
        let mut pending = Vec::new();
        let mut racks_to_ensure = BTreeSet::new();
        for identified in explored_managed_hosts.iter_mut() {
            if host_bmc_ips(&identified.explored_host)
                .all(|bmc_ip| ingested_bmc_ips.contains(bmc_ip))
            {
                skipped_existing_hosts += 1;
                continue;
            }
            let host_bmc_ip = &identified.explored_host.host_bmc_ip;
            if !ingested_bmc_ips.contains(host_bmc_ip)
                && let Some(rack_id) = expected_explored_endpoint_index
                    .matched_expected_machine(host_bmc_ip)
                    .and_then(|expected| expected.data.rack_id.as_ref())
            {
                racks_to_ensure.insert(rack_id.clone());
            }
            pending.push(identified);
        }
        if skipped_existing_hosts > 0 {
            tracing::info!(
                skipped_existing_hosts,
                "Skipped existing hosts during machine creation"
            );
        }

        CreationRun {
            creator: self,
            expected_explored_endpoint_index,
            pending: pending.into_iter().peekable(),
            budget: CreationBudget::new(
                self.config.machines_created_per_run,
                self.creation_concurrency,
            ),
            racks_to_ensure: racks_to_ensure.into_iter().collect(),
            pass_interval: self.config.switch_and_power_shelf_pass_interval,
            last_pass: Instant::now(),
        }
    }

    /// One creation attempt on `identified`, with the Event for its outcome.
    async fn create_identified_host(
        &self,
        identified: &mut IdentifiedManagedHost,
        expected_machine: Option<&ExpectedMachine>,
    ) -> CreationAttempt {
        let IdentifiedManagedHost {
            explored_host,
            report,
            primary_interface_selection,
        } = identified;
        let start = Instant::now();
        let result = self
            .create_managed_host_with_selection(
                explored_host,
                report,
                expected_machine,
                *primary_interface_selection,
                &self.database_connection,
            )
            .await;
        CreationAttempt {
            created: matches!(result, Ok(ManagedHostCreation::Created { .. })),
            event: creation_finished_event(explored_host, result, start.elapsed()),
        }
    }

    /// Creates the rack rows of `rack_ids` in one short transaction before
    /// the first host is dispatched, so concurrent hosts of a new rack find
    /// the row instead of racing to insert it. It runs while nothing is in
    /// flight and takes no segment lock. A failure is logged and not retried
    /// in this run; `ensure_rack_exists` in the host transaction remains the
    /// fallback.
    async fn ensure_racks_before_dispatch(&self, rack_ids: &[RackId]) {
        let result = async {
            let mut txn = self.database_connection.txn_begin().await?;
            for rack_id in rack_ids {
                crate::ensure_rack_exists(&mut txn, rack_id).await?;
            }
            txn.commit().await?;
            SiteExplorerResult::Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(
                rack_count = rack_ids.len(),
                %error,
                "Could not ensure the racks before dispatching their hosts; the host transactions retry"
            );
        }
    }

    /// Creates machines for an identified managed host.
    ///
    /// Existing hosts are left unchanged.
    ///
    /// Returns `true` only when new machines have been created.
    ///
    /// Prepares DPU loopbacks and ASNs through the configured allocators
    /// before the machine transaction, then attaches them after interface writes.
    /// ASN allocation failures remain nonfatal; existing remote ownership is reused.
    ///
    /// Requires a matching `expected_machine` entry.
    pub async fn create_managed_host(
        &self,
        explored_host: &ExploredManagedHost,
        report: &mut EndpointExplorationReport,
        expected_machine: Option<&ExpectedMachine>,
        pool: &PgPool,
    ) -> SiteExplorerResult<bool> {
        let creation = self
            .create_managed_host_with_selection(explored_host, report, expected_machine, None, pool)
            .await?;
        Ok(matches!(creation, ManagedHostCreation::Created { .. }))
    }

    /// Creates a managed host with its transient report selection available for
    /// the initial desired boot interface metadata.
    ///
    /// The source is recorded only when its selected MAC becomes the durable
    /// target; target resolution may legitimately choose another interface.
    ///
    /// Records an observation for each attempted stage: admission, the creation
    /// transaction, and after-commit repair when a host was committed. Rejected
    /// preparation reaches none of those stages.
    ///
    /// Once the attempt holds its admission permit, `machine_creation_timeout`
    /// bounds the transaction and the repair together. A transaction still
    /// running at the deadline fails the attempt and discards its connection;
    /// a repair still running then counts as a failed admin address
    /// reconciliation of the created host.
    #[tracing::instrument(skip_all, name = "ingest_managed_host")]
    async fn create_managed_host_with_selection(
        &self,
        explored_host: &ExploredManagedHost,
        report: &mut EndpointExplorationReport,
        expected_machine: Option<&ExpectedMachine>,
        primary_interface_selection: Option<HostPrimaryInterfaceSelection>,
        pool: &PgPool,
    ) -> SiteExplorerResult<ManagedHostCreation> {
        trace_propagation::MachineTraceAttributes {
            bmc_ip: Some(explored_host.host_bmc_ip),
            managed_host_bmc_ip: Some(explored_host.host_bmc_ip),
            ..Default::default()
        }
        .record_on(&tracing::Span::current());
        let Some(expected_machine) = expected_machine else {
            tracing::warn!(
                host_bmc_ip_address = %explored_host.host_bmc_ip,
                "Refusing to create managed host, expected machines entry not found"
            );
            return Ok(ManagedHostCreation::SkippedUnexpected);
        };

        let dpu_ids = explored_host
            .dpus
            .iter()
            .map(|dpu| dpu.machine_id_if_valid_report())
            .collect::<Result<Vec<_>, _>>()?;
        let existing_host = db::machine::DpuHostAssociations::load(pool, &dpu_ids)
            .await?
            .common_host_machine_id()?;
        let host_dpu_policy = HostDpuPolicy::resolve(
            Some(expected_machine.data.dpu_policy),
            self.config.dpu_policy,
        );
        let reservations = if existing_host.is_some()
            || (dpu_ids.is_empty() && !host_dpu_policy.expects_managed_dpus())
        {
            // Existing hosts ignore future ingestion intent. Nic
            // and Ignore retain declarations without allocating loopbacks.
            Vec::new()
        } else {
            db::expected_dpu_loopback_reservation::find_for_machine(
                pool,
                expected_machine.bmc_mac_address,
            )
            .await?
        };
        if dpu_ids.is_empty() && !reservations.is_empty() {
            return Err(SiteExplorerError::internal(
                "DPU loopback declarations exist but discovery reported no DPUs; defer creation"
                    .to_string(),
            ));
        }
        let mut reservations_by_dpu = HashMap::new();
        for (index, reservation) in reservations.iter().enumerate() {
            let matching = explored_host
                .dpus
                .iter()
                .filter(|dpu| {
                    dpu.report.dpu_oob_mac_address() == Some(reservation.dpu_oob_net0_mac_address)
                })
                .collect::<Vec<_>>();
            let [dpu] = matching.as_slice() else {
                let reported_macs = explored_host
                    .dpus
                    .iter()
                    .filter_map(|dpu| dpu.report.dpu_oob_mac_address())
                    .map(|mac| mac.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(SiteExplorerError::internal(format!(
                    "cannot resolve DPU loopback MAC {} unambiguously from discovery ({} matching DPUs; selected OS/admin MACs: [{reported_macs}]); defer creation",
                    reservation.dpu_oob_net0_mac_address,
                    matching.len()
                )));
            };
            let id = dpu.machine_id_if_valid_report()?;
            if reservations_by_dpu.insert(id, index).is_some() {
                return Err(SiteExplorerError::internal(format!(
                    "multiple loopback MAC declarations resolve to DPU {id}; defer creation"
                )));
            }
        }

        // Resolve siblings together so later provider calls cannot age the
        // first reservation past its attachment deadline. `join_all` drains every
        // result and retains report order for Integrated assignment below.
        let preparations = join_all(dpu_ids.into_iter().map(|machine_id| {
            let requested_loopback_v4 = reservations_by_dpu
                .get(&machine_id)
                .and_then(|&index| reservations[index].loopback_ipv4);
            let requested_loopback_v6 = reservations_by_dpu
                .get(&machine_id)
                .and_then(|&index| reservations[index].loopback_ipv6);
            async move {
                // Erase the nested provider future's type here so tracing the
                // creation does not exceed Rust's Send-check recursion limit.
                let loopback = async {
                    if existing_host.is_some() {
                        // Existing hosts skip creation before attachment, so
                        // they need no IPv6 preparation.
                        PreparedDpuLoopback::prepare(
                            pool,
                            &self.resource_pool_registry,
                            &self.common_pools,
                            machine_id.into(),
                            None,
                            &self.preparation_cancel_token,
                            self.instrumentation.clone(),
                        )
                        .await
                    } else {
                        PreparedDpuLoopback::prepare_with_ipv6(
                            pool,
                            &self.resource_pool_registry,
                            &self.common_pools,
                            machine_id.into(),
                            requested_loopback_v4,
                            requested_loopback_v6,
                            &self.preparation_cancel_token,
                            self.instrumentation.clone(),
                        )
                        .await
                    }
                }
                .boxed();
                tokio::join!(
                    loopback,
                    PreparedDpuAsn::prepare(
                        &self.instrumentation,
                        pool,
                        &self.resource_pool_registry,
                        &self.common_pools,
                        machine_id.into(),
                        &self.preparation_cancel_token,
                    ),
                )
            }
        }))
        .await;
        let mut resources = HostDpuResources {
            existing_host,
            reservations,
            reservations_by_dpu,
            loopbacks: Vec::with_capacity(preparations.len()),
            asns: Vec::with_capacity(preparations.len()),
        };
        let mut preparation_error = None;
        for (loopback, asn) in preparations {
            match loopback {
                Ok(prepared) => resources.loopbacks.push(prepared),
                Err(error) if preparation_error.is_none() => preparation_error = Some(error),
                Err(_) => {}
            }
            match asn {
                Ok(prepared) => resources.asns.push(prepared),
                Err(error) if preparation_error.is_none() => preparation_error = Some(error),
                Err(_) => {}
            }
        }

        let creation = async {
            if let Some(error) = preparation_error {
                return Err(error.into());
            }
            let admission_start = Instant::now();
            let needs_bounded_admission = resources
                .loopbacks
                .iter()
                .any(PreparedDpuLoopback::has_provider_reservation)
                || resources
                    .asns
                    .iter()
                    .any(PreparedDpuAsn::has_provider_reservation);
            let admission =
                acquire_admin_admission(needs_bounded_admission, &self.preparation_cancel_token)
                    .await;
            record_creation_stage(
                ManagedHostCreationStage::AdmissionWait,
                admission_start.elapsed(),
                &self.instrumentation,
            );
            let admission = admission?;
            // The deadline starts with the permit, so the admission wait does
            // not shorten it.
            let deadline = attempt_deadline(self.config.machine_creation_timeout);
            let transaction_start = Instant::now();
            let creation = until(deadline, async {
                // Dropped at the deadline, the session discards its connection
                // instead of leaving it to the pool's release check, which
                // waits for the unanswered statement without a timeout.
                let mut session = db::DbSessionGuard::acquire(pool).await?;
                let creation = Box::pin(self.create_managed_host_in_transaction(
                    session.as_pgconn(),
                    explored_host,
                    report,
                    expected_machine,
                    primary_interface_selection,
                    &resources,
                ))
                .await;
                session.return_to_pool();
                creation
            })
            .await
            .unwrap_or_else(|| {
                Err(SiteExplorerError::internal(
                    "managed host creation transaction exceeded machine_creation_timeout and was abandoned"
                        .to_string(),
                ))
            });
            record_creation_stage(
                ManagedHostCreationStage::Transaction,
                transaction_start.elapsed(),
                &self.instrumentation,
            );
            Ok::<_, SiteExplorerError>((creation?, admission, deadline))
        }
        .await;
        // Attached requests ignore cancellation. This also abandons a
        // preparation a concurrent writer made unnecessary before commit.
        // A transaction abandoned at the deadline is not rolled back first.
        for prepared in &resources.loopbacks {
            if let Err(error) = prepared.cancel(pool).await {
                tracing::error!(machine_id = %prepared.machine_id(), %error, "Could not save DPU loopback cancellation");
            }
        }
        for prepared in &resources.asns {
            if let Err(error) = prepared.cancel(pool).await {
                tracing::error!(machine_id = %prepared.machine_id(), error = %error, "Could not save DPU ASN cancellation");
            }
        }
        let (creation, _admin_admission, deadline) = creation?;

        if let ManagedHostCreation::Created { host_machine_id } = creation {
            record_machine_identity(&host_machine_id.into(), Some(explored_host.host_bmc_ip));
            // Normalize host admin address ownership now that every DPU-backed
            // host interface is attached and the primary flags are committed.
            let repair_start = Instant::now();
            reconcile_host_admin_addresses_after_commit(
                pool,
                &host_machine_id,
                deadline,
                &self.instrumentation,
            )
            .await;
            record_creation_stage(
                ManagedHostCreationStage::AfterCommitRepair,
                repair_start.elapsed(),
                &self.instrumentation,
            );
        }

        Ok(creation)
    }

    /// Initializes a new host's desired target in its inventory transaction.
    async fn initialize_desired_boot_interface(
        txn: &mut PgConnection,
        machine_id: &HostMachineId,
        primary_interface_selection: Option<HostPrimaryInterfaceSelection>,
        declared_primary: Option<MacAddress>,
        bf4_host_pf_alignment_enabled: bool,
    ) -> SiteExplorerResult<()> {
        let interfaces = MachineInterfaces::load(txn, machine_id).await?;
        if let Some(target) = interfaces.proposed_boot_interface_target(None) {
            if bf4_host_pf_alignment_enabled
                && !db::machine::try_lock_group_for_update(txn, machine_id.as_machine_id()).await?
            {
                return Err(db::DatabaseError::FailedPrecondition(format!(
                    "machine group for {machine_id} changed or is busy; retry",
                ))
                .into());
            }
            // Only the controller checkpoint may publish an initial automatic BF4 target.
            if bf4_host_pf_alignment_enabled
                && db::machine::bf4_host_pf_initialization_pending(txn, machine_id).await?
            {
                return Ok(());
            }
            let selection_source =
                initial_selection_source(&target, primary_interface_selection, declared_primary);
            db::machine_desired_boot_interface::initialize_if_unset(
                txn,
                machine_id,
                &target,
                selection_source,
            )
            .await?;
        }
        Ok(())
    }

    /// Creates inventory in one transaction on `connection`, holding admin
    /// segment locks in allocation mode for new DPU-backed hosts. Existing hosts
    /// cause a read-only rollback. After a new host commits, the caller
    /// normalizes its admin addresses.
    async fn create_managed_host_in_transaction(
        &self,
        connection: &mut PgConnection,
        explored_host: &ExploredManagedHost,
        report: &mut EndpointExplorationReport,
        expected_machine: &ExpectedMachine,
        primary_interface_selection: Option<HostPrimaryInterfaceSelection>,
        resources: &HostDpuResources<'_>,
    ) -> SiteExplorerResult<ManagedHostCreation> {
        let machine_data = Some(&expected_machine.data);
        let mut managed_host = ManagedHost::init(explored_host);
        let mut txn = Transaction::begin_inner(connection).await?;
        let host_dpu_policy = HostDpuPolicy::resolve(
            Some(expected_machine.data.dpu_policy),
            self.config.dpu_policy,
        );
        if resources.existing_host.is_none()
            && (!explored_host.dpus.is_empty() || host_dpu_policy.expects_managed_dpus())
        {
            // Preparation can call a provider outside this transaction. Fence
            // all host intent before taking admin or interface locks so a
            // concurrent edit retries instead of attaching stale reservations.
            db::expected_dpu_loopback_reservation::lock_for_machine(
                &mut txn,
                expected_machine.bmc_mac_address,
            )
            .await?;
            let reservations = db::expected_dpu_loopback_reservation::find_for_machine(
                &mut txn,
                expected_machine.bmc_mac_address,
            )
            .await?;
            if reservations != resources.reservations {
                return Err(SiteExplorerError::internal(
                    "DPU loopback declarations changed during preparation; retry creation"
                        .to_string(),
                ));
            }
        }
        for prepared in &resources.loopbacks {
            prepared.check_identity(&mut txn).await?;
        }
        for prepared in &resources.asns {
            prepared.check_identity(&mut txn).await?;
        }

        // Zero-dpu case: If the explored host had no DPUs, we can create the machine now
        if managed_host.explored_host.dpus.is_empty() {
            if let Some(machine_id) = self
                .create_zero_dpu_host(
                    &mut txn,
                    &managed_host,
                    report,
                    expected_machine.bmc_mac_address,
                    machine_data,
                )
                .await?
            {
                managed_host.machine_id = Some(machine_id);
            } else {
                txn.rollback().await?;
                return Ok(ManagedHostCreation::SkippedExisting);
            }
            tracing::info!("Created managed_host with zero DPUs");
        }

        let mut dpu_ids = vec![];
        for dpu_report in managed_host.explored_host.dpus.iter() {
            // machine_id_if_valid_report makes sure that all optional fields on dpu_report are
            // actually set (like the machine-id etc) and returns the machine_id if everything
            // is valid.
            let dpu_machine_id = dpu_report.machine_id_if_valid_report()?;
            dpu_ids.push(dpu_machine_id);
        }

        let host_associations = db::machine::DpuHostAssociations::load(&mut txn, &dpu_ids).await?;
        let existing_host = host_associations.common_host_machine_id()?;
        // An attempt that skipped ingestion intent must not become a creation.
        if resources.existing_host.is_some() && resources.existing_host != existing_host {
            return Err(SiteExplorerError::internal(
                "DPU host attachments changed during preparation; retry creation".to_string(),
            ));
        }

        if existing_host.is_some() {
            // A stale creation candidate can already have an attached host.
            // The complete DPU set was validated above; leave existing state unchanged.
            txn.rollback().await?;
            return Ok(ManagedHostCreation::SkippedExisting);
        }

        // Advisory-lock the admin segments, in the allocators' mode, before the
        // first machine-interface row write (`attach_dpu_to_host` allocates
        // each DPU-backed host link), so the allocator's own segment locks
        // re-acquire held keys and this transaction never requests a segment
        // lock after a row lock.
        if !managed_host.explored_host.dpus.is_empty() {
            db::machine_interface::lock_all_admin_segments_for_allocation(txn.as_pgconn()).await?;
            // IPv4 allocation uses shared segment locks; force cleanup needs
            // them exclusively. Recheck after that fence and hold it through
            // creation, so an intervening create/delete cannot become absence.
            for prepared in &resources.loopbacks {
                prepared.check_identity(&mut txn).await?;
            }
            for prepared in &resources.asns {
                prepared.check_identity(&mut txn).await?;
            }
        }

        for (dpu_report, dpu_machine_id) in
            managed_host.explored_host.dpus.iter().zip(dpu_ids.iter())
        {
            let reservation = resources
                .reservations_by_dpu
                .get(dpu_machine_id)
                .map(|&index| &resources.reservations[index]);
            self.create_dpu(&mut txn, dpu_report, report)
                .await?
                .ok_or_else(|| {
                    SiteExplorerError::internal(format!(
                        "BUG: DPU machine {} was already found, but we already verified that it did not exist?",
                        dpu_machine_id,
                    ))
                })?;

            // Creating a DPU leaves an already-owned interface alone. Before
            // committing a reservation, require the same ownership as a restore.
            if let Some(reservation) = reservation
                && !db::machine_interface::dpu_owns_oob_mac(
                    txn.as_pgconn(),
                    dpu_machine_id,
                    reservation.dpu_oob_net0_mac_address,
                )
                .await?
            {
                return Err(SiteExplorerError::internal(format!(
                    "cannot verify ownership of loopback MAC {} for DPU {dpu_machine_id}; defer creation",
                    reservation.dpu_oob_net0_mac_address,
                )));
            }
            let host_machine_id = self
                .attach_dpu_to_host(&mut txn, &managed_host, dpu_report, machine_data)
                .await?;
            managed_host.machine_id = Some(host_machine_id);
        }

        // Every host link exists before the machine-group configuration updates.
        for prepared in &resources.loopbacks {
            prepared.attach(&mut txn).await?;
        }
        for prepared in &resources.asns {
            prepared.attach(&mut txn).await?;
        }

        // Now since all DPUs are created, update host and DPUs state correctly.
        let host_machine_id = managed_host.machine_id.ok_or_else(|| {
            SiteExplorerError::internal(format!(
                "Failed to get machine ID for host: {managed_host:#?}"
            ))
        })?;

        db::machine::update_state(
            &mut txn,
            &host_machine_id,
            &ManagedHostState::ConfigureAstra {
                configure_astra_state: ConfigureAstraState::EnableNics,
            },
        )
        .await?;

        if self
            .dpf_based_dpu_provisioning_possible(&mut txn, &host_machine_id)
            .await?
        {
            db::machine::mark_machine_ingestion_done_with_dpf(&mut txn, &host_machine_id).await?;
        }

        let mut rack_profile_id = None;
        if let Some(rack_id) = machine_data.and_then(|d| d.rack_id.as_ref()) {
            tracing::info!(%rack_id, %host_machine_id, "Ensuring rack exists for host machine");
            if let Some(rack) = crate::ensure_rack_exists(&mut txn, rack_id).await? {
                tracing::info!(
                    %rack_id,
                    %host_machine_id,
                    rack = ?rack,
                    "Rack exists"
                );
                rack_profile_id = rack.rack_profile_id;
            }
        }

        // Own a declared integrated boot NIC so a managed-DPU host can boot from it
        // while its DPUs stay managed: BF4 keeps DPU networking primary, while
        // legacy hosts promote the HostInband NIC and retire dormant DPU admin links below.
        // Only for hosts with explored DPUs -- a zero-DPU host's NICs (including
        // a declared primary) are already owned by `create_zero_dpu_host`.
        if !managed_host.explored_host.dpus.is_empty() {
            self.own_declared_host_boot_nic(&mut txn, &host_machine_id, report, machine_data)
                .await?;
        }

        // Attribute only the selected DPU-backed NIC; a pending boot prediction does not select the current networking primary.
        // Zero-DPU and integrated-NIC adoption already record their networking decision.
        if let Some(primary) =
            db::machine_interface::find_by_machine_ids(&mut txn, &[host_machine_id])
                .await?
                .remove(&host_machine_id)
                .unwrap_or_default()
                .into_iter()
                .find(|row| row.primary_interface && row.attached_dpu_machine_id.is_some())
        {
            let source = primary_interface_selection
                .filter(|selection| selection.mac_address == primary.mac_address)
                .map_or(InterfaceSelectionSource::LegacyUnknown, |selection| {
                    selection.source
                });
            db::machine_interface::set_primary_interface_selection(
                &mut txn,
                &host_machine_id,
                source,
                false,
            )
            .await?;
        }

        // Refresh adopted NIC IDs before deriving initial intent so creation publishes one consistent target.
        if self.config.bf4_host_pf_alignment_enabled
            && let Some(interfaces) = NicBootInterfaces::new(explored_host.host_bmc_ip, report)
        {
            let bmc_interface = db::machine_interface::find_by_mac_address(
                &mut txn,
                expected_machine.bmc_mac_address,
            )
            .await?
            .into_iter()
            .find(|interface| {
                interface.machine_id == Some(host_machine_id.into())
                    && interface.addresses.contains(&explored_host.host_bmc_ip)
            })
            .ok_or_else(|| {
                db::DatabaseError::FailedPrecondition(format!(
                    "BMC interface changed while creating host {host_machine_id}; retry",
                ))
            })?;
            if interfaces.persist(&mut txn, bmc_interface.id).await? != Some(host_machine_id) {
                return Err(db::DatabaseError::FailedPrecondition(format!(
                    "BMC association changed while creating host {host_machine_id}; retry",
                ))
                .into());
            }
        }

        Self::initialize_desired_boot_interface(
            &mut txn,
            &host_machine_id,
            primary_interface_selection,
            machine_data.and_then(ExpectedMachineData::declared_primary_mac),
            self.config.bf4_host_pf_alignment_enabled,
        )
        .await?;

        if let (Some(rack_id), Some(machine_info_provider)) =
            (&expected_machine.data.rack_id, &self.machine_info_provider)
        {
            let Some(rack_profile_id) = rack_profile_id.as_ref() else {
                return Err(SiteExplorerError::InvalidArgument(format!(
                    "rack {rack_id} has no rack_profile_id for RMS slot and tray lookup for host machine {host_machine_id}"
                )));
            };

            let Some(rack_profile) = self.rack_profiles.get(rack_profile_id.as_str()) else {
                return Err(SiteExplorerError::InvalidArgument(format!(
                    "rack profile {rack_profile_id} is not configured for RMS slot and tray lookup for host machine {host_machine_id}"
                )));
            };

            machine_info_provider
                .validate_profile(rack_profile)
                .map_err(|error| SiteExplorerError::InvalidArgument(error.to_string()))?;
        }

        txn.commit().await?;

        Ok(ManagedHostCreation::Created { host_machine_id })
    }

    async fn dpf_based_dpu_provisioning_possible(
        &self,
        txn: &mut PgConnection,
        host_machine_id: &HostMachineId,
    ) -> SiteExplorerResult<bool> {
        let managed_host =
            db::managed_host::load_snapshot(txn, host_machine_id, LoadSnapshotOptions::default())
                .await?
                .ok_or_else(|| {
                    SiteExplorerError::internal(format!(
                        "managed host {host_machine_id} disappeared while being created"
                    ))
                })?;

        Ok(dpf_based_dpu_provisioning_possible(
            &managed_host,
            self.dpf_enabled_at_site,
            false,
        ))
    }

    /// Creates a zero-DPU host when its interface inventory is still unowned.
    /// Returns a machine ID only when a new host has been created.
    async fn create_zero_dpu_host(
        &self,
        txn: &mut PgConnection,
        managed_host: &ManagedHost<'_>,
        report: &mut EndpointExplorationReport,
        bmc_mac_address: MacAddress,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<Option<HostMachineId>> {
        let mac_addresses = report.host_mac_addresses_for_predicted_machine(machine_data);

        if !matches!(
            find_zero_dpu_host(txn, bmc_mac_address, &mac_addresses).await?,
            ZeroDpuHostLookup::NotFound
        ) {
            return Ok(None);
        }

        let declared_primary = machine_data.and_then(|data| data.declared_primary_mac());
        let primary_mac = zero_dpu_primary_mac(
            txn,
            None,
            &mac_addresses,
            declared_primary,
            self.config.retained_boot_interface_window,
        )
        .await?;

        // Resolve the machine ID before borrowing interface IDs from the report.
        let machine_id = match managed_host.machine_id {
            Some(machine_id) => machine_id,
            None => PredictedHostMachineId::try_from(*report.generate_machine_id(true)?.unwrap())?
                .into(),
        };
        let report_boot_interface_ids: Vec<(MacAddress, &str)> = mac_addresses
            .iter()
            .filter_map(|mac| report.find_interface_id_for_mac(*mac).map(|id| (*mac, id)))
            .collect();

        tracing::info!(%machine_id, "Minted predicted host ID for zero-DPU machine");

        let existing_machine = db::machine::find_one(
            &mut *txn,
            &machine_id,
            MachineSearchConfig {
                include_predicted_host: true,
                ..Default::default()
            },
        )
        .await?;

        if let Some(existing_machine) = existing_machine {
            // There's already a machine with this ID, but we already looked above for machines with
            // the same MAC address as this one, so something's weird here. Log this host's mac
            // addresses and the ones from the colliding hosts to help in diagnosis.
            let existing_macs = existing_machine
                .status
                .hardware_info
                .as_ref()
                .map(|hw| hw.all_mac_addresses())
                .unwrap_or_default();
            tracing::warn!(
                %machine_id,
                existing_mac_addresses = ?existing_macs,
                predicted_host_mac_addresses = ?mac_addresses,
                "Predicted host already exists, with different mac addresses from this one. Potentially multiple machines with same serial number?"
            );
            return Ok(None);
        }

        self.create_machine_from_explored_managed_host(
            txn,
            managed_host,
            &machine_id,
            machine_data,
        )
        .await?;

        crate::host_interfaces::reconcile(
            txn,
            &machine_id,
            &mac_addresses,
            &report_boot_interface_ids,
            primary_mac,
            if primary_mac.is_some() && primary_mac == declared_primary {
                InterfaceSelectionSource::ExpectedMachine
            } else {
                InterfaceSelectionSource::LegacyUnknown
            },
        )
        .await?;

        Ok(Some(machine_id))
    }

    /// Owns a declared integrated (non-DPU) host NIC as a managed-DPU host's
    /// HostInband boot interface, so a host with managed DPUs can still boot from
    /// an integrated NIC. BF4 keeps this NIC secondary so DPU admin networking
    /// remains usable. Other generations carry `primary` into `machine_interfaces`
    /// on first DHCP; their DPUs stay explored and linked, and their admin links
    /// go dormant in `reconcile_admin_addresses_for_host` once this NIC is primary.
    ///
    /// Mirrors the host-NIC ownership in `create_zero_dpu_host`, but for the
    /// one declared NIC reached from the managed-DPU path. No-op when nothing is
    /// declared, or when the declared NIC is already owned (e.g. a declared DPU
    /// host-PF, which `attach_dpu_to_host` already owns).
    async fn own_declared_host_boot_nic(
        &self,
        txn: &mut PgConnection,
        host_machine_id: &HostMachineId,
        report: &EndpointExplorationReport,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<()> {
        let Some(declared_mac) = machine_data.and_then(|data| data.declared_primary_mac()) else {
            return Ok(());
        };

        // A BF4 declaration selects boot independently of the HBN-backed networking primary.
        let primary_interface = !self.config.bf4_host_pf_alignment_enabled
            || !db::machine::host_has_bf4_dpu(txn, host_machine_id).await?;
        if let Some(existing) = db::machine_interface::find_by_mac_address(&mut *txn, declared_mac)
            .await?
            .into_iter()
            .next()
        {
            if let Some(existing_machine_id) = existing.machine_id {
                // Owned by THIS host already (e.g. a declared DPU host-PF): its
                // primary flag is settled by the DPU attach / promotion paths.
                // Owned by a DIFFERENT machine: the declaration names a MAC that
                // already belongs elsewhere -- surface it rather than silently
                // dropping the declared boot NIC (mirrors create_zero_dpu_host).
                if existing_machine_id != host_machine_id.into() {
                    return Err(SiteExplorerError::AlreadyFoundError {
                        kind: "MachineInterface",
                        id: declared_mac.to_string(),
                    });
                }
                return Ok(());
            }
            // Adopt an anonymous leased boot NIC; only legacy primary promotion demotes the interim DPU link.
            if primary_interface {
                db::machine_interface::demote_primary_interfaces_for_machine(host_machine_id, txn)
                    .await?;
            }
            if existing.primary_interface != primary_interface {
                db::machine_interface::set_primary_interface(&existing.id, primary_interface, txn)
                    .await?;
            }
            db::machine_interface::associate_interface_with_machine(
                &existing.id,
                MachineInterfaceAssociation::Machine((*host_machine_id).into()),
                txn,
            )
            .await?;
            if primary_interface {
                // Record networking intent only when this adoption actually selects the NIC as primary.
                db::machine_interface::set_primary_interface_selection(
                    txn,
                    host_machine_id,
                    InterfaceSelectionSource::ExpectedMachine,
                    true,
                )
                .await?;
            }
            tracing::info!(
                declared_mac_address = %declared_mac, %host_machine_id,
                primary_interface,
                "Adopted declared integrated boot NIC for managed-DPU host",
            );
            return Ok(());
        }

        // A prediction may already exist from a prior ingestion of this host --
        // don't mint a second one. One owned by a different machine is the same
        // contradiction as the machine_interface case above, so surface it rather
        // than silently dropping the declaration.
        if let Some(existing_prediction) =
            db::predicted_machine_interface::find_by_mac_address(&mut *txn, declared_mac).await?
        {
            if existing_prediction.machine_id != (*host_machine_id).into() {
                return Err(SiteExplorerError::AlreadyFoundError {
                    kind: "PredictedMachineInterface",
                    id: declared_mac.to_string(),
                });
            }
            // Demote older BF4 boot predictions without changing legacy prediction flags.
            if !primary_interface && existing_prediction.primary_interface {
                db::predicted_machine_interface::set_primary_interface(
                    existing_prediction.id,
                    false,
                    txn,
                )
                .await?;
            }
            return Ok(());
        }

        // BF4 boot predictions stay secondary on first DHCP; legacy primary predictions still demote the interim DPU link.
        let boot_interface_id = report.find_interface_id_for_mac(declared_mac);
        db::predicted_machine_interface::create(
            NewPredictedMachineInterface {
                machine_id: host_machine_id,
                mac_address: declared_mac,
                expected_network_segment_type: NetworkSegmentType::HostInband,
                boot_interface_id,
                primary_interface,
            },
            txn,
        )
        .await?;
        tracing::info!(
            declared_mac_address = %declared_mac, %host_machine_id,
            primary_interface,
            "Minted HostInband boot-NIC prediction for managed-DPU host",
        );
        Ok(())
    }

    // create_dpu does everything needed to create a DPU as part of a newly discovered managed host.
    // If the DPU does not exist in the machines table, the function creates a new DPU machine and
    // configures it appropriately, returning the new `Machine`.
    // If the DPU already exists in the machines table, this is a no-op and returns `None`.
    //
    // Prepared IPv4, IPv6 and ASN resources attach after all interfaces have
    // been written. The full network
    // configuration and its group version bump wait until
    // `attach_dpu_to_host` wires the host link in `machine_interfaces`; only
    // then can `try_update_network_config` observe both siblings and keep their
    // versions equal.
    async fn create_dpu(
        &self,
        txn: &mut PgConnection,
        explored_dpu: &ExploredDpu,
        host_report: &EndpointExplorationReport,
    ) -> SiteExplorerResult<Option<AnyMachine>> {
        if let Some(dpu_machine) = self.create_dpu_machine(txn, explored_dpu).await? {
            Self::ensure_dpu_oob_interface_ownership(txn, explored_dpu).await?;
            let dpu_machine_id: &MachineId = explored_dpu.report.machine_id.as_ref().unwrap();
            let dpu_bmc_info = explored_dpu.bmc_info();
            // Persist accepted host BF4 evidence before boot-NIC adoption checks the DPU topology.
            let dpu_hw_info = if self.config.bf4_host_pf_alignment_enabled {
                explored_dpu.hardware_info_with_host_inventory(
                    host_report,
                    &self.config.host_bluefield_rules,
                )?
            } else {
                explored_dpu.hardware_info()?
            };
            self.update_machine_topology(txn, dpu_machine_id, dpu_bmc_info, dpu_hw_info)
                .await?;
            return Ok(Some(dpu_machine));
        }
        Ok(None)
    }

    // 1) Create a machine for this host using the passed machine_id
    // 2) Update the "machine_topologies" table with the bmc info for this host
    async fn create_machine_from_explored_managed_host(
        &self,
        txn: &mut PgConnection,
        managed_host: &ManagedHost<'_>,
        predicted_machine_id: &MachineId,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<()> {
        record_machine_identity(
            predicted_machine_id,
            managed_host.explored_host.bmc_info().ip,
        );
        _ = db::machine::create(
            txn,
            Some((&self.common_pools, &self.instrumentation)),
            predicted_machine_id,
            ManagedHostState::Created,
            machine_data,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        let hardware_info = HardwareInfo::default();
        self.update_machine_topology(
            txn,
            predicted_machine_id,
            managed_host.explored_host.bmc_info(),
            hardware_info,
        )
        .await
    }

    // Ensure the DPU's OOB interface is owned as soon as it appears. If DHCP has already created
    // the interface, associate it directly. Otherwise record a trusted prediction that DHCP can
    // promote atomically. DiscoverMachine requires this ownership before returning credentials, so
    // deferring the association to a later Site Explorer sweep would strand the DPU in discovery.
    async fn ensure_dpu_oob_interface_ownership(
        txn: &mut PgConnection,
        explored_dpu: &ExploredDpu,
    ) -> SiteExplorerResult<bool> {
        let dpu_machine_id: &MachineId = explored_dpu.report.machine_id.as_ref().unwrap();
        let oob_net0_mac = explored_dpu.report.dpu_oob_mac_address();

        if let Some(oob_net0_mac) = oob_net0_mac {
            return db::machine_interface::ensure_dpu_oob_interface_ownership(
                txn,
                dpu_machine_id,
                oob_net0_mac,
            )
            .await
            .map_err(|error| match error {
                db::DatabaseError::AlreadyFoundError { kind, id } => {
                    SiteExplorerError::AlreadyFoundError { kind, id }
                }
                error => error.into(),
            });
        }

        Ok(false)
    }

    // TODO(txn_held_across_await):
    // There's a false positive with the way the function is rewritten by the tracing::instrument
    // macro, the lint needs fixing to detect this.
    #[allow(
        txn_held_across_await,
        reason = "false positive from tracing::instrument macro rewrite; tracked in TODO above"
    )]
    #[tracing::instrument(skip_all, name = "ingest_dpu")]
    // Prepared loopbacks and ASN attach after all host interfaces exist.
    // An existing row needs no insertion.
    async fn create_dpu_machine(
        &self,
        txn: &mut PgConnection,
        explored_dpu: &ExploredDpu,
    ) -> SiteExplorerResult<Option<AnyMachine>> {
        let dpu_machine_id = explored_dpu.report.machine_id.as_ref().unwrap();
        record_machine_identity(dpu_machine_id, explored_dpu.bmc_info().ip);
        match db::machine::find_one(&mut *txn, dpu_machine_id, MachineSearchConfig::default())
            .await?
        {
            // Do nothing if machine exists. It'll be reprovisioned via redfish
            Some(_existing_machine) => Ok(None),
            None => match db::machine::create(
                txn,
                None,
                dpu_machine_id,
                ManagedHostState::Created,
                None,
                CURRENT_STATE_MODEL_VERSION,
            )
            .await
            {
                Ok(machine) => {
                    tracing::info!(machine_id = %dpu_machine_id, "Created DPU machine");
                    Ok(Some(machine))
                }
                Err(e) => {
                    tracing::error!(error = %e, "Can't create DPU machine");
                    Err(e.into())
                }
            },
        }
    }

    async fn attach_dpu_to_host(
        &self,
        txn: &mut PgConnection,
        explored_host: &ManagedHost<'_>,
        explored_dpu: &ExploredDpu,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<HostMachineId> {
        let dpu_hw_info = explored_dpu.hardware_info()?;
        // Create Host proactively.
        // In case host interface is created, this method will return existing one, instead
        // creating new everytime.
        let host_machine_interface =
            db::machine_interface::create_host_machine_dpu_interface_proactively(
                txn,
                Some(&dpu_hw_info),
                explored_dpu.report.machine_id.as_ref().unwrap(),
                self.config.admin_fnn_enabled,
                self.config.retained_boot_interface_window,
                self.config.bf4_host_pf_alignment_enabled,
            )
            .await?;

        if host_machine_interface.machine_id.is_some() {
            return Err(SiteExplorerError::internal(format!(
                "The host's machine interface for DPU {} already has the machine ID set--something is wrong: {:#?}",
                explored_dpu.report.machine_id.as_ref().unwrap(),
                host_machine_interface
            )));
        }

        let host_machine_id = self
            .configure_host_machine(
                txn,
                explored_host,
                &host_machine_interface,
                explored_dpu,
                machine_data,
            )
            .await?;

        db::machine_interface::associate_interface_with_machine(
            &host_machine_interface.id,
            MachineInterfaceAssociation::Machine(host_machine_id.into()),
            txn,
        )
        .await?;

        Ok(host_machine_id)
    }

    async fn update_machine_topology(
        &self,
        txn: &mut PgConnection,
        machine_id: &MachineId,
        mut bmc_info: BmcInfo,
        hardware_info: HardwareInfo,
    ) -> SiteExplorerResult<()> {
        let _topology =
            db::machine_topology::create_or_update(txn, machine_id, &hardware_info).await?;

        // Forge scout will update this topology with a full information.
        db::machine_topology::set_topology_update_needed(txn, machine_id, true).await?;

        // call enrich_mac_address to fill the MAC address info from the machine_interfaces table
        db::bmc_metadata::enrich_mac_address(
            &mut bmc_info,
            "SiteExplorer::update_machine_topology".to_string(),
            txn,
            machine_id,
            true,
        )
        .await?;

        db::bmc_metadata::update_bmc_network_into_machine_interfaces(
            txn,
            machine_id,
            &mut bmc_info,
        )
        .await?;

        Ok(())
    }

    // configure_host_machine configures the host's machine with the specific interface. It returns the host's machine ID.
    //
    // Normally, a host will have a single machine interface because the majority of hosts (for now) have a single DPU.
    // If a host has multiple DPUs, the host machine will have a machine interface for each DPU.
    // However, all of the host machine interfaces must be attached to the same host machine (and host machine-id).
    // Until this point, all of these interfaces will be marked as the "primary" interface by default.
    //
    // configure_host_machine handles two cases:
    // 1) host_machine_interface is the primary interface for this host: generate the machine ID for this host and use it to actually create the machine for the host.
    // 2) host_machine_interface is *not* the primary interface for this host: set "primary_interface" to false for this machine interface. Return the host ID generated from (1)
    //
    // The first DPU that we attach to the host is designated as the primary DPU; the associate host machine interface is designated is the primary interface.
    // Therefore, the primary interface is guaranteed to be configured prior to any secondary interface.
    #[allow(clippy::too_many_arguments)]
    async fn configure_host_machine(
        &self,
        txn: &mut PgConnection,
        explored_host: &ManagedHost<'_>,
        host_machine_interface: &MachineInterfaceSnapshot,
        explored_dpu: &ExploredDpu,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<HostMachineId> {
        match &explored_host.machine_id {
            Some(host_machine_id) => {
                // This is not the primary interface for this host
                // The primary interface *must* have already been created for this host (otherwise something very bad has happened)
                db::machine_interface::set_primary_interface(
                    &host_machine_interface.id,
                    false,
                    txn,
                )
                .await?;
                Ok(*host_machine_id)
            }
            None => {
                // This is the primary interface for the host.
                // 1. Generate the ID for the host from *this* DPU's hw info
                // 2. Add an entry for this host in the machines table (with a machine-id from (1)).
                let host_machine_id = self
                    .create_host_from_dpu_hw_info(
                        txn,
                        explored_host.explored_host,
                        explored_dpu,
                        machine_data,
                    )
                    .await?;

                tracing::info!(
                    ?host_machine_interface.id,
                    machine_id = %host_machine_id,
                    "Created host machine proactively in site-explorer",
                );

                db::machine_interface::set_primary_interface(&host_machine_interface.id, true, txn)
                    .await?;
                Ok(host_machine_id.into())
            }
        }
    }

    // 1) Generate the host's machine ID from the DPU's hardware info
    // 2) Create a machine for this host using the machine ID from (1)
    // 3) Update the "machine_topologies" table with the bmc info for this host
    async fn create_host_from_dpu_hw_info(
        &self,
        txn: &mut PgConnection,
        explored_host: &ExploredManagedHost,
        explored_dpu: &ExploredDpu,
        machine_data: Option<&ExpectedMachineData>,
    ) -> SiteExplorerResult<PredictedHostMachineId> {
        let dpu_hw_info = explored_dpu.hardware_info()?;
        let predicted_machine_id = host_id_from_dpu_hardware_info(&dpu_hw_info).map_err(|e| {
            SiteExplorerError::InvalidArgument(format!("hardware info missing: {e}"))
        })?;

        record_machine_identity(&predicted_machine_id, explored_host.bmc_info().ip);
        let _host_machine = db::machine::create(
            txn,
            Some((&self.common_pools, &self.instrumentation)),
            &predicted_machine_id,
            ManagedHostState::Created,
            machine_data,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;

        let host_bmc_info = explored_host.bmc_info();
        let host_hardware_info = HardwareInfo::default();
        self.update_machine_topology(
            txn,
            &predicted_machine_id,
            host_bmc_info,
            host_hardware_info,
        )
        .await?;

        Ok(PredictedHostMachineId::try_from(predicted_machine_id)?)
    }
}

/// One finished `create_identified_host` call.
struct CreationAttempt {
    created: bool,
    event: ManagedHostCreationFinished,
}

/// The hosts of one run that still need a creation attempt, with the run's
/// creation budget. Built by `MachineCreator::creation_run`.
pub(super) struct CreationRun<'a> {
    creator: &'a MachineCreator,
    expected_explored_endpoint_index: &'a ExploredEndpointIndex,
    /// Hosts with a BMC still without a machine, in creation order. Each
    /// attempt counts toward the cap.
    pending: Peekable<std::vec::IntoIter<&'a mut IdentifiedManagedHost>>,
    budget: CreationBudget,
    /// Distinct racks of the pending hosts still without a machine, in id
    /// order. The first `create_hosts` call takes and creates them.
    racks_to_ensure: Vec<RackId>,
    pass_interval: Duration,
    last_pass: Instant,
}

/// Why `CreationRun::create_hosts` returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CreationProgress {
    /// Every pending host within the cap has had its attempt.
    Done,
    /// `switch_and_power_shelf_pass_interval` has elapsed and hosts remain to
    /// dispatch: pending hosts within the cap. Nothing is in
    /// flight, so the caller can run the switch and power shelf pass and call
    /// `create_hosts` again.
    PassDue,
}

impl<'a> CreationRun<'a> {
    /// Creates the pending hosts in order, up to `machine_creation_concurrency`
    /// at once, each in its own transaction under its own admission permit,
    /// and awaits every in-flight creation before returning.
    /// `machines_created_per_run` is applied at dispatch and counts in-flight
    /// creations. The first call creates the racks the pending hosts need
    /// before it dispatches anything,
    /// unless the cap lets it dispatch no pending host. Once
    /// `switch_and_power_shelf_pass_interval` has elapsed since the run
    /// started or since the last pass, dispatching stops, the in-flight
    /// creations drain, and this returns `PassDue` while hosts remain to
    /// dispatch. A zero interval never pauses.
    pub(super) async fn create_hosts(
        &mut self,
        metrics: &mut SiteExplorationMetrics,
    ) -> CreationProgress {
        let creator = self.creator;
        let expected_explored_endpoint_index = self.expected_explored_endpoint_index;
        let racks_to_ensure = std::mem::take(&mut self.racks_to_ensure);
        if !racks_to_ensure.is_empty() && !self.budget.exhausted() {
            creator.ensure_racks_before_dispatch(&racks_to_ensure).await;
        }
        let creation_attempt = move |identified: &'a mut IdentifiedManagedHost| {
            let expected_machine = expected_explored_endpoint_index
                .matched_expected_machine(&identified.explored_host.host_bmc_ip);
            creator.create_identified_host(identified, expected_machine)
        };
        let mut in_flight = FuturesUnordered::new();
        let mut pass_due = false;
        loop {
            while !pass_due && self.budget.can_dispatch() {
                let Some(identified) = self.pending.next() else {
                    break;
                };
                self.budget.dispatched();
                in_flight.push(creation_attempt(identified));
            }
            let Some(attempt) = in_flight.next().await else {
                break;
            };
            self.budget.finished(attempt.created);
            if attempt.created {
                metrics.created_machines += 1;
            }
            self.creator.instrumentation.emit(attempt.event);
            if !self.pass_interval.is_zero() && self.last_pass.elapsed() >= self.pass_interval {
                pass_due = true;
            }
        }

        let hosts_remain = self.pending.peek().is_some() && !self.budget.exhausted();
        if pass_due && hosts_remain {
            self.last_pass = Instant::now();
            CreationProgress::PassDue
        } else {
            CreationProgress::Done
        }
    }
}

/// The per-run creation cap applied at dispatch. In-flight creations count
/// against the cap, so `created` never exceeds it, and a finished attempt
/// that created nothing frees its slot and keeps the cap.
#[derive(Debug)]
struct CreationBudget {
    cap: u64,
    concurrency: usize,
    in_flight: usize,
    created: u64,
}

impl CreationBudget {
    fn new(cap: u64, concurrency: usize) -> Self {
        Self {
            cap,
            concurrency,
            in_flight: 0,
            created: 0,
        }
    }

    /// Whether another creation may start now.
    fn can_dispatch(&self) -> bool {
        self.in_flight < self.concurrency && !self.exhausted()
    }

    /// Whether the cap leaves nothing more to dispatch, counting in-flight
    /// creations.
    fn exhausted(&self) -> bool {
        self.created + (self.in_flight as u64) >= self.cap
    }

    fn dispatched(&mut self) {
        self.in_flight += 1;
    }

    fn finished(&mut self, created: bool) {
        self.in_flight -= 1;
        if created {
            self.created += 1;
        }
    }
}

/// The in-flight creation bound: the configured value, at least 1 and at
/// most one below the admission permit count, so the other gated flows keep
/// a permit while creation runs. With a single permit one creation still
/// runs and holds it.
fn creation_concurrency(configured: u64, admission_permits: usize) -> usize {
    let ceiling = admission_permits.saturating_sub(1).max(1);
    let configured = usize::try_from(configured).unwrap_or(usize::MAX).max(1);
    if configured > ceiling {
        tracing::warn!(
            configured,
            ceiling,
            admission_permits,
            "machine_creation_concurrency exceeds the admin-lock admission permits minus one; using the ceiling"
        );
    }
    configured.min(ceiling)
}

/// What one `create_managed_host_with_selection` call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedHostCreation {
    /// A host machine and its DPU machines were created.
    Created { host_machine_id: HostMachineId },
    /// The host already exists or its interfaces are owned; no state was changed.
    SkippedExisting,
    /// No `expected_machines` record matched the host.
    SkippedUnexpected,
}

/// The Event for one finished creation attempt on `host`.
fn creation_finished_event(
    host: &ExploredManagedHost,
    result: SiteExplorerResult<ManagedHostCreation>,
    latency: Duration,
) -> ManagedHostCreationFinished {
    match result {
        Ok(ManagedHostCreation::Created { host_machine_id }) => {
            ManagedHostCreationFinished::Created {
                latency,
                host_bmc_ip_address: host.host_bmc_ip,
                host_machine_id,
                dpu_count: host.dpus.len(),
            }
        }
        Ok(ManagedHostCreation::SkippedExisting) => {
            ManagedHostCreationFinished::SkippedExisting { latency }
        }
        Ok(ManagedHostCreation::SkippedUnexpected) => {
            ManagedHostCreationFinished::SkippedUnexpected { latency }
        }
        Err(error) => ManagedHostCreationFinished::Failed {
            latency,
            host_bmc_ip_address: host.host_bmc_ip,
            error: error.to_string(),
        },
    }
}

fn record_creation_stage(
    stage: ManagedHostCreationStage,
    latency: Duration,
    instrumentation: &Instrumentation,
) {
    instrumentation.emit(ManagedHostCreationStageFinished { stage, latency });
}

/// Initializes host admin address ownership in its own transaction after
/// managed-host creation commits. The host reconciler repeats it for the
/// hosts it revisits.
///
/// `reconcile_admin_addresses_for_host` takes the admin segment advisory
/// locks before any row lock when it has a repair to make, so it cannot run
/// inside the managed-host transaction, which locks interface and machine
/// rows first.
///
/// A repair still running at `deadline` is dropped and counted as failed. The
/// host is left as it was, and the host reconciler retries the repair when it
/// next revisits the host.
pub(crate) async fn reconcile_host_admin_addresses_after_commit(
    pool: &PgPool,
    host_machine_id: &HostMachineId,
    deadline: Option<tokio::time::Instant>,
    instrumentation: &Instrumentation,
) {
    let repair = Box::pin(
        db::machine_interface::reconcile_admin_addresses_after_commit(
            pool,
            host_machine_id,
            instrumentation,
        ),
    );
    let error = match until(deadline, repair).await {
        Some(Ok(_)) => return,
        Some(Err(error)) => error.to_string(),
        None => {
            "admin address repair exceeded machine_creation_timeout and was abandoned".to_string()
        }
    };
    instrumentation.emit(SiteExplorerHostAdminAddressReconcileFailed {
        host_machine_id: *host_machine_id,
        error,
    });
}

/// When an attempt that holds its admission permit from now on must have
/// finished. `None`, no deadline, when `timeout` is too long to add to the
/// current time, which configuration loading rules out.
pub(crate) fn attempt_deadline(timeout: Duration) -> Option<tokio::time::Instant> {
    tokio::time::Instant::now().checked_add(timeout)
}

/// Runs `work` until `deadline`. `None` when the deadline came first; `work`
/// is then dropped.
async fn until<T>(
    deadline: Option<tokio::time::Instant>,
    work: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, work).await.ok(),
        None => Some(work.await),
    }
}

/// The BMC IPs of `host`: its own BMC, then each DPU BMC.
fn host_bmc_ips(host: &ExploredManagedHost) -> impl Iterator<Item = &IpAddr> {
    std::iter::once(&host.host_bmc_ip).chain(host.dpus.iter().map(|dpu| &dpu.bmc_ip))
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::MetricsCapture;
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, Check, check_cases_async, check_values};
    use carbide_uuid::machine::{MachineIdSource, MachineType};

    use super::*;

    /// `Ok` is how long the work ran before it returned; `Err` is how long it
    /// ran before it was abandoned.
    #[tokio::test(start_paused = true)]
    async fn work_runs_until_the_attempt_deadline() {
        let secs = Duration::from_secs;
        // input: (machine_creation_timeout, how long the work takes)
        check_cases_async(
            [
                Case {
                    scenario: "work that returns before the deadline keeps its result",
                    input: (secs(60), secs(59)),
                    expect: Yields(secs(59)),
                },
                Case {
                    scenario: "work still running at the deadline is abandoned then",
                    input: (secs(60), secs(86_400)),
                    expect: FailsWith(secs(60)),
                },
                // Configuration loading rejects the next two timeouts.
                Case {
                    scenario: "a zero timeout abandons the work at once instead of disabling the deadline",
                    input: (Duration::ZERO, secs(86_400)),
                    expect: FailsWith(Duration::ZERO),
                },
                Case {
                    scenario: "a timeout too long to add to the current time sets no deadline instead of panicking",
                    input: (Duration::MAX, secs(86_400)),
                    expect: Yields(secs(86_400)),
                },
            ],
            |(timeout, work_duration)| async move {
                let start = tokio::time::Instant::now();
                let work = tokio::time::sleep(work_duration);
                match until(attempt_deadline(timeout), work).await {
                    Some(()) => Ok(start.elapsed()),
                    None => Err(start.elapsed()),
                }
            },
        )
        .await;
    }

    /// A repair whose statement never returns is abandoned at the deadline.
    /// The call returns then without an error for its caller, counts one
    /// failed reconciliation, and discards its connection.
    #[sqlx_test]
    async fn admin_address_repair_is_abandoned_at_the_deadline(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        const TIMEOUT: Duration = Duration::from_secs(2);

        let host_machine_id: HostMachineId = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [7; 32],
            MachineType::Host,
        )
        .try_into()?;
        let metrics = MetricsCapture::owned();
        // The repair's first read of the host's interfaces waits on this lock.
        let mut gate = pool.txn_begin().await?;
        sqlx::query("LOCK TABLE machine_interfaces IN ACCESS EXCLUSIVE MODE")
            .execute(gate.as_mut())
            .await?;

        let start = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(60),
            reconcile_host_admin_addresses_after_commit(
                &pool,
                &host_machine_id,
                attempt_deadline(TIMEOUT),
                metrics.instrumentation(),
            ),
        )
        .await
        .expect("the repair returns at its deadline");

        assert!(
            start.elapsed() >= TIMEOUT,
            "the repair waits behind the lock until the deadline"
        );
        assert_eq!(
            metrics.counter_delta(
                "carbide_site_explorer_host_admin_address_reconcile_failures_total",
                &[]
            ),
            1.0
        );
        assert_eq!(
            (pool.size() as usize).saturating_sub(pool.num_idle()),
            1,
            "the server still runs the abandoned read, yet only the lock holder's connection is checked out"
        );
        gate.rollback().await?;

        Ok(())
    }

    struct BudgetCase {
        cap: u64,
        concurrency: usize,
        /// Outcomes of the attempts finished after the first dispatch round.
        finished: Vec<bool>,
    }

    #[derive(Debug, PartialEq)]
    struct BudgetState {
        dispatched: usize,
        created: u64,
        can_dispatch: bool,
        exhausted: bool,
    }

    #[test]
    fn creation_budget_cases() {
        check_values(
            [
                Check {
                    scenario: "the cap counts in-flight creations",
                    input: BudgetCase {
                        cap: 2,
                        concurrency: 3,
                        finished: vec![],
                    },
                    expect: BudgetState {
                        dispatched: 2,
                        created: 0,
                        can_dispatch: false,
                        exhausted: true,
                    },
                },
                Check {
                    scenario: "an attempt that created nothing frees its slot and keeps the cap",
                    input: BudgetCase {
                        cap: 2,
                        concurrency: 3,
                        finished: vec![false],
                    },
                    expect: BudgetState {
                        dispatched: 2,
                        created: 0,
                        can_dispatch: true,
                        exhausted: false,
                    },
                },
                Check {
                    scenario: "creations spend the cap",
                    input: BudgetCase {
                        cap: 2,
                        concurrency: 3,
                        finished: vec![true, true],
                    },
                    expect: BudgetState {
                        dispatched: 2,
                        created: 2,
                        can_dispatch: false,
                        exhausted: true,
                    },
                },
                Check {
                    scenario: "concurrency 1 dispatches one host at a time",
                    input: BudgetCase {
                        cap: 4,
                        concurrency: 1,
                        finished: vec![true],
                    },
                    expect: BudgetState {
                        dispatched: 1,
                        created: 1,
                        can_dispatch: true,
                        exhausted: false,
                    },
                },
                Check {
                    scenario: "a full concurrency limit prevents another creation",
                    input: BudgetCase {
                        cap: 4,
                        concurrency: 1,
                        finished: vec![],
                    },
                    expect: BudgetState {
                        dispatched: 1,
                        created: 0,
                        can_dispatch: false,
                        exhausted: false,
                    },
                },
                Check {
                    scenario: "a zero cap dispatches no creation",
                    input: BudgetCase {
                        cap: 0,
                        concurrency: 3,
                        finished: vec![],
                    },
                    expect: BudgetState {
                        dispatched: 0,
                        created: 0,
                        can_dispatch: false,
                        exhausted: true,
                    },
                },
            ],
            |BudgetCase {
                 cap,
                 concurrency,
                 finished,
             }| {
                let mut budget = CreationBudget::new(cap, concurrency);
                let mut dispatched = 0;
                while budget.can_dispatch() {
                    budget.dispatched();
                    dispatched += 1;
                }
                for created in finished {
                    budget.finished(created);
                }
                BudgetState {
                    dispatched,
                    created: budget.created,
                    can_dispatch: budget.can_dispatch(),
                    exhausted: budget.exhausted(),
                }
            },
        );
    }

    #[test]
    fn creation_concurrency_stays_below_the_admission_permits() {
        check_values(
            [
                Check {
                    scenario: "a value below the ceiling is used as configured",
                    input: (4, 16),
                    expect: 4,
                },
                Check {
                    scenario: "a value at the permit count is clamped to one below it",
                    input: (16, 16),
                    expect: 15,
                },
                Check {
                    scenario: "zero creates hosts one at a time",
                    input: (0, 16),
                    expect: 1,
                },
                Check {
                    scenario: "a single permit still allows one creation",
                    input: (4, 1),
                    expect: 1,
                },
            ],
            |(configured, admission_permits)| creation_concurrency(configured, admission_permits),
        );
    }
}
