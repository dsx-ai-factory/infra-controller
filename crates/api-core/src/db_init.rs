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

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use carbide_network::virtualization::VpcVirtualizationType;
use carbide_resource_pool::{ResourcePoolBackendError, database_transaction};
use carbide_uuid::domain::DomainId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use db::db_read::PgPoolReader;
use db::dns::domain;
use db::network_segment::{ConfiguredAdminVpc, reconcile_network_defs};
use db::vpc::{self, VpcRowLock};
use db::work_lock_manager::{AcquireLockError, WorkLock};
use db::{ObjectColumnFilter, TransactionVending as _, dpu_agent_upgrade_policy, network_segment};
use itertools::Itertools;
use model::dns::{Domain, NewDomain};
use model::firmware::AgentUpgradePolicyChoice;
use model::machine::upgrade_policy::AgentUpgradePolicy;
use model::metadata::Metadata;
use model::network_prefix::NewNetworkPrefix;
use model::network_segment::{
    NetworkDefinition, NetworkSegment, NetworkSegmentType, NewNetworkSegment,
};
use model::resource_pool::OwnerType;
use model::vpc::{NewVpc, VpcDefinition, VpcStatus, VpcVirtualizationTypeCapabilities};
use sqlx::{Pool, Postgres};

use crate::CarbideError;
use crate::api::Api;
use crate::handlers::network_segment::{
    SEGMENT_COMPLETION_TIMEOUT, SegmentAllocations, SegmentPreparationError, segment_sql_until,
    validate_segment_persistence,
};

const STATIC_ASSIGNMENTS_IPV4_PREFIX: &str = "169.254.254.254/32";
const STATIC_ASSIGNMENTS_IPV6_PREFIX: &str = "100::/128";

/// Creates the configured initial domain when the `domains` table is empty.
///
/// Returns `true` only if this call inserts the domain. Existing rows, even
/// deleted ones, return `false`.
pub(crate) async fn create_initial_domain(
    db_pool: sqlx::pool::Pool<Postgres>,
    domain_name: &str,
) -> Result<bool, CarbideError> {
    let mut txn = db_pool.txn_begin().await?;
    let domains = domain::find_by(&mut txn, ObjectColumnFilter::<domain::IdColumn>::All).await?;
    if domains.is_empty() {
        let domain = NewDomain::new(domain_name);
        let created = db::dns::domain::persist_first(&domain, &mut txn)
            .await?
            .is_some();
        txn.commit().await?;
        Ok(created)
    } else {
        let names: Vec<String> = domains.into_iter().map(|d| d.name).collect();
        if !names.iter().any(|n| n == domain_name) {
            tracing::warn!(
                domain_name,
                domains = ?names,
                "Initial domain name in config file does not match existing database domains",
            );
        }
        Ok(false)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InitialNetworkDomainSelection {
    Selected(DomainId),
    NoForwardDomain,
    Ambiguous(Vec<String>),
}

/// Select the forward domain used by configured initial network segments.
///
/// Reverse-DNS zones share the domains table and must not make a sole forward
/// domain appear ambiguous.
fn select_initial_network_domain(
    domains: &[Domain],
    configured_domain_name: Option<&str>,
) -> InitialNetworkDomainSelection {
    let forward_domains = domains
        .iter()
        .filter(|domain| {
            let name = domain.name.trim_end_matches('.');
            !matches!(name, "in-addr.arpa" | "ip6.arpa")
                && db::dns::normalize_reverse_zone_name(name).is_none()
        })
        .collect_vec();

    if let Some(domain_name) = configured_domain_name {
        let configured_domains = forward_domains
            .iter()
            .filter(|domain| domain.name == domain_name)
            .collect_vec();
        if let [domain] = configured_domains.as_slice() {
            return InitialNetworkDomainSelection::Selected(domain.id);
        }
    }

    match forward_domains.as_slice() {
        [] => InitialNetworkDomainSelection::NoForwardDomain,
        [domain] => InitialNetworkDomainSelection::Selected(domain.id),
        domains => InitialNetworkDomainSelection::Ambiguous(
            domains
                .iter()
                .map(|domain| domain.name.clone())
                .sorted()
                .collect(),
        ),
    }
}

/// Seed configured networks and report whether a forward domain allowed seeding to run.
pub(crate) async fn create_initial_networks(
    api: &Api,
    db_pool: &Pool<Postgres>,
    networks: &HashMap<String, NetworkDefinition>,
) -> Result<bool, CarbideError> {
    let domains = db::dns::domain::find_by(
        &mut api.db_reader(),
        ObjectColumnFilter::<db::dns::domain::IdColumn>::All,
    )
    .await?;
    let domain_id = match select_initial_network_domain(
        &domains,
        api.runtime_config.initial_domain_name.as_deref(),
    ) {
        InitialNetworkDomainSelection::Selected(domain_id) => domain_id,
        InitialNetworkDomainSelection::NoForwardDomain => {
            tracing::warn!("No forward domain configured, skipping initial network creation");
            return Ok(false);
        }
        InitialNetworkDomainSelection::Ambiguous(forward_domains) => {
            tracing::warn!(
                ?forward_domains,
                configured_domain_name = ?api.runtime_config.initial_domain_name,
                "Multiple forward domains, skipping initial network creation",
            );
            return Ok(false);
        }
    };
    let externally_prepared = networks
        .values()
        .any(|def| SegmentAllocations::requires_external_preparation(api, def.segment_type.into()));
    if !externally_prepared {
        create_initial_network_batch(api, db_pool, networks, domain_id).await?;
        return Ok(true);
    }
    // An individual commit can create the internal anchor before later names
    // are processed. A declaration using that name would adopt the wrong row.
    if networks.contains_key(network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME) {
        return Err(CarbideError::InvalidArgument(format!(
            "configured network name `{}` is reserved for static IP assignments",
            network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME
        )));
    }
    let admin_networks = if enabled_admin_fnn(api).is_some() {
        // Detect conflicting Admin declarations before committing the first segment.
        db::network_segment::configured_admin_vpc(&mut api.db_reader(), networks).await?;
        Some(networks)
    } else {
        None
    };
    // Audit with the shared routing lock; the write phases retain lock_checks.
    crate::handlers::tenant_prefix_overlap::validate_retained_state(api).await?;
    db::network_segment::diagnose_dropped_network_defs(
        &mut api.db_reader(),
        networks,
        &api.instrumentation,
    )
    .await?;
    // Each prepared pair reaches its entity transaction before we ask for the
    // next segment. Earlier commits survive a later provider or SQL failure.
    for (name, def) in networks.iter().sorted_by_key(|(name, _)| *name) {
        // Boxed: this future is large enough to overflow a 2 MiB test-thread stack.
        Box::pin(create_initial_network_individually(
            api,
            name,
            def,
            domain_id,
            admin_networks,
        ))
        .await?;
    }
    // Earlier segments are committed. Shutdown can stop this site-wide audit
    // without imposing a provider reservation deadline on normal SQL work.
    api.cancel_token
        .run_until_cancelled(Box::pin(async {
            let mut txn = db_pool.txn_begin().await?;
            db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
            repair_initial_network_dns(api, &mut txn, networks, domain_id).await?;
            crate::handlers::tenant_prefix_overlap::validate_retained_state_in_transaction(
                api, &mut txn,
            )
            .await?;
            txn.commit().await?;
            Ok::<(), CarbideError>(())
        }))
        .await
        .ok_or(CarbideError::ResourcePoolCancelled {
            operation: "configured network startup reconciliation",
        })??;
    Ok(true)
}

/// Entity-transaction allocators retain startup's original whole-batch rollback.
async fn create_initial_network_batch(
    api: &Api,
    db_pool: &Pool<Postgres>,
    networks: &HashMap<String, NetworkDefinition>,
    domain_id: DomainId,
) -> Result<(), CarbideError> {
    let mut txn = db_pool.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    let mut to_create = reconcile_network_defs(&mut txn, networks, &api.instrumentation).await?;
    // Keep assignment order repeatable when the configuration map is rebuilt.
    to_create.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    // The batch holds the routing lock throughout. Check for a retiring
    // attachment once before doing per-segment VPC selection.
    let admin_is_draining = enabled_admin_fnn(api).is_some()
        && to_create.iter().any(|(_, def)| {
            NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin
        })
        && db::network_segment::has_draining_admin_segment(&mut *txn).await?;
    // During a drain, a named sibling can identify the retiring VPC as the
    // intended target for the entire batch, regardless of declaration order.
    let admin_target = if admin_is_draining {
        db::network_segment::configured_admin_vpc(&mut txn, networks).await?
    } else {
        None
    };
    let mut created = Vec::new();
    for (name, def) in to_create {
        if waits_for_admin_replacement(admin_target.as_ref(), &def) {
            continue;
        }
        let ns = NewNetworkSegment::build_from(&name, domain_id, &def)?;
        let (mut ns, _) = configure_segment_vpc(
            &mut txn,
            ns,
            &def,
            VpcRowLock::None,
            admin_target.as_ref().map(|vpc| vpc.name.as_str()),
        )
        .await?;
        if admin_is_draining && ns.segment_type == NetworkSegmentType::Admin {
            // The global pass reconciles this VPC's VNI after the native batch commits.
            let AdminVpcTarget::Ready(target) =
                select_initial_admin_target(&mut txn, ns.vpc_id, None, None, None).await?
            else {
                continue;
            };
            // Save the attachment before DBDelete can remove the site's last reference.
            ns.vpc_id = target;
        }
        let allocations = SegmentAllocations::entity_transaction(&ns);
        // Whole-batch startup allocates SVI addresses in update_network_segments_svi_ip.
        persist_initial_network(api, &mut txn, &name, &def, ns, &allocations, false).await?;
        created.push(name);
    }
    repair_initial_network_dns(api, &mut txn, networks, domain_id).await?;
    crate::handlers::tenant_prefix_overlap::validate_retained_state_in_transaction(api, &mut txn)
        .await?;
    txn.commit().await?;
    for name in created {
        tracing::info!(network_segment_name = %name, "Created network segment");
    }
    Ok(())
}

async fn persist_initial_network(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    name: &str,
    def: &NetworkDefinition,
    ns: NewNetworkSegment,
    allocations: &SegmentAllocations<'_>,
    allocate_svi_ip: bool,
) -> Result<model::network_segment::NetworkSegment, CarbideError> {
    let segment_id = ns.id;
    tracing::info!(
        network_segment_name = name,
        network_segment = ?ns,
        "Creating network segment from config",
    );
    let segment = crate::handlers::network_segment::save_initial_segment(
        api,
        txn,
        ns,
        allocate_svi_ip,
        allocations,
    )
    .await?;
    db::network_segment::insert_network_def(txn, name, segment_id, def).await?;
    Ok(segment)
}

async fn repair_initial_network_dns(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    networks: &HashMap<String, NetworkDefinition>,
    domain_id: DomainId,
) -> Result<(), CarbideError> {
    let static_assignments = ensure_static_assignments_segment(api, txn, Some(domain_id)).await?;
    let network_definition_names = networks.keys().cloned().collect_vec();
    let prefixes = db::network_prefix::find_persisted_for_network_definitions(
        &mut *txn,
        &network_definition_names,
    )
    .await?;
    ensure_segment_and_anchor_zones(txn, prefixes, &static_assignments).await
}

/// Collect both segments' reverse zones before taking the sorted DNS locks.
async fn ensure_segment_and_anchor_zones(
    txn: &mut db::Transaction<'_>,
    mut prefixes: Vec<ipnetwork::IpNetwork>,
    anchor: &NetworkSegment,
) -> Result<(), CarbideError> {
    if !anchor.is_marked_as_deleted() {
        prefixes.extend(anchor.prefixes.iter().map(|prefix| prefix.prefix));
    }
    db::dns::ensure_reverse_zones(&prefixes, txn).await?;
    Ok(())
}

// A replica waits this long to acquire the name or for cleanup to free capacity.
// An allocation started near the end of either wait has its own deadline.
const INITIAL_NETWORK_WAIT_TIMEOUT: Duration = Duration::from_secs(90);
// Retry a held name lease every 100 ms within the name-acquisition wait.
const INITIAL_NETWORK_LOCK_RETRY: Duration = Duration::from_millis(100);
// After observing pending cleanup, retry allocation once per second within that wait.
const INITIAL_NETWORK_CLEANUP_RETRY: Duration = Duration::from_secs(1);

async fn lock_initial_network(api: &Api, name: &str) -> Result<WorkLock, CarbideError> {
    let work_key = format!("initial-network-segment:{name}");
    let acquire = async {
        loop {
            match api
                .work_lock_manager_handle
                .try_acquire_lock(work_key.clone())
                .await
            {
                Ok(lock) => return Ok(lock),
                Err(AcquireLockError::WorkAlreadyLocked(_)) => {
                    tokio::time::sleep(INITIAL_NETWORK_LOCK_RETRY).await
                }
                Err(AcquireLockError::Database(error)) => return Err(error.into()),
                Err(error) => {
                    return Err(CarbideError::UnavailableError(format!(
                        "could not acquire {work_key}: {error}"
                    )));
                }
            }
        }
    };
    // If cancellation wins after SQL acquired a lease, the manager's existing
    // handoff can leave it until its normal expiry (60 seconds by default).
    api.cancel_token
        .run_until_cancelled(tokio::time::timeout(INITIAL_NETWORK_WAIT_TIMEOUT, acquire))
        .await
        .ok_or_else(|| {
            CarbideError::from(ResourcePoolBackendError::Cancelled {
                operation: "configured network creation lock",
            })
        })?
        .map_err(|_| {
            CarbideError::from(ResourcePoolBackendError::DeadlineExceeded {
                operation: "configured network creation lock",
            })
        })?
}

async fn initial_network_phase<T>(
    api: &Api,
    phase: impl Future<Output = Result<T, CarbideError>>,
) -> Result<T, CarbideError> {
    initial_network_phase_until(
        api,
        tokio::time::Instant::now() + SEGMENT_COMPLETION_TIMEOUT,
        phase,
    )
    .await
}

async fn initial_network_phase_until<T>(
    api: &Api,
    deadline: tokio::time::Instant,
    phase: impl Future<Output = Result<T, CarbideError>>,
) -> Result<T, CarbideError> {
    segment_sql_until(
        api,
        deadline,
        "configured network creation transaction",
        phase,
    )
    .await
}

/// Check whether this caller still needs to create the named segment while
/// holding its startup and prefix locks. If another caller created a matching
/// segment, save its missing config snapshot. Draining or ambiguous names wait.
async fn reconcile_initial_network(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    name: &str,
    def: &NetworkDefinition,
    domain_id: DomainId,
    prepared: Option<&InitialNetworkAttempt>,
    admin_target: Option<&ConfiguredAdminVpc>,
) -> Result<bool, CarbideError> {
    if waits_for_admin_replacement(admin_target, def) {
        return Ok(false);
    }
    let missing = reconcile_initial_network_candidate(
        api,
        txn,
        name,
        def,
        domain_id,
        prepared,
        admin_target.map(|vpc| vpc.name.as_str()),
    )
    .await?;
    if !missing {
        ensure_initial_network_reverse_zones(api, txn, name, domain_id).await?;
    }
    Ok(missing)
}

async fn reconcile_initial_network_candidate(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    name: &str,
    def: &NetworkDefinition,
    domain_id: DomainId,
    prepared: Option<&InitialNetworkAttempt>,
    admin_vpc_name: Option<&str>,
) -> Result<bool, CarbideError> {
    let expected = prepared.map(|attempt| &attempt.segment);
    let admin = enabled_admin_fnn(api)
        .filter(|_| NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin);
    let candidates = db::network_segment::find_reconciliation_candidates(txn, name).await?;
    if candidates.draining {
        return Ok(db::network_segment::reconcile_network_def_with_candidates(
            txn,
            name,
            def,
            &candidates,
            &api.instrumentation,
        )
        .await?);
    }
    let segment_id = match candidates.live.as_slice() {
        [] => return Ok(true),
        [id] => *id,
        _ if expected.is_some() => {
            return Err(CarbideError::FailedPrecondition(format!(
                "configured network `{name}` has multiple concurrent segments"
            )));
        }
        _ => {
            return Ok(db::network_segment::reconcile_network_def_with_candidates(
                txn,
                name,
                def,
                &candidates,
                &api.instrumentation,
            )
            .await?);
        }
    };
    let stored = db::network_segment::stored_def_with_segment_id(&mut *txn, name).await?;
    if expected.is_none() && stored.as_ref().is_some_and(|(id, _)| *id != segment_id) {
        return Ok(db::network_segment::reconcile_network_def_with_candidates(
            txn,
            name,
            def,
            &candidates,
            &api.instrumentation,
        )
        .await?);
    }
    // An external reservation can outlive the seeding process. Check a row
    // without a saved declaration on restart just as we would after the RPC.
    // Integrated batch startup keeps its existing name-based backfill.
    let declaration;
    let expected = match expected {
        None if stored.is_none() => {
            declaration = NewNetworkSegment::build_from(name, domain_id, def)?;
            Some(&declaration)
        }
        other => other,
    };
    let mut actual = load_initial_network(txn, segment_id).await?;
    // An existing snapshot may describe an older, differently typed segment.
    let admin = admin.filter(|_| actual.config.segment_type == NetworkSegmentType::Admin);
    let needs_admin_repair = admin.is_some()
        && (expected.is_some()
            || actual.config.vpc_id.is_none()
            || actual.prefixes.iter().any(|prefix| prefix.svi_ip.is_none()));
    let retained_vpc_name = stored.as_ref().and_then(|(_, def)| def.vpc_name.as_deref());
    let configured_vpc_name = if expected.is_none() && stored.is_some() {
        retained_vpc_name.or(admin_vpc_name)
    } else if admin.is_some() {
        def.vpc_name.as_deref().or(admin_vpc_name)
    } else {
        def.vpc_name.as_deref()
    };
    let configured_vpc =
        if expected.is_some() || (needs_admin_repair && actual.config.vpc_id.is_none()) {
            match configured_vpc_name {
                Some(vpc_name) => {
                    Some(find_configured_vpc(txn, name, vpc_name, VpcRowLock::Mutation).await?)
                }
                None => None,
            }
        } else {
            None
        };
    let mut target_id = configured_vpc.as_ref().map(|vpc| vpc.id);
    if let Some(expected) = expected {
        if let Some(admin) = admin
            && target_id.is_none()
        {
            // Exclude the racing segment from target selection. If the last old
            // attachment disappeared, recheck the VPC we saw before preparation.
            let inherited = prepared.and_then(|attempt| attempt.inherited_vpc);
            let AdminVpcTarget::Ready(target) =
                select_initial_admin_target(txn, None, Some(segment_id), admin.vpc_vni, inherited)
                    .await?
            else {
                return Ok(false);
            };
            target_id = target;
        }
        let compatible_vpc = match (actual.config.vpc_id, target_id) {
            (Some(actual), Some(expected)) => actual == expected,
            (None, None) => true,
            (None, Some(_)) => admin.is_some(), // Repair an unattached Admin winner.
            (Some(_), None) => false,
        };
        if !initial_network_matches(&actual, expected) || !compatible_vpc {
            return Err(CarbideError::FailedPrecondition(format!(
                "network segment `{name}` does not match the startup declaration"
            )));
        }
        if let Some(vpc) = configured_vpc {
            vpc.config
                .network_virtualization_type
                .ensure_supports_segment(&actual)?;
        }
    }
    if needs_admin_repair && let Some(admin) = admin {
        // Retained declarations keep their attachment on configuration drift.
        // New attachments and concurrent winners use the current site target.
        let explicit_vpc_id = if expected.is_none() {
            actual.config.vpc_id.or(target_id)
        } else {
            target_id
        };
        let Some(vpc) = resolve_initial_admin_vpc(api, txn, explicit_vpc_id, admin).await? else {
            return Ok(false);
        };
        vpc.config
            .network_virtualization_type
            .ensure_supports_segment(&actual)?;
        if actual.config.vpc_id.is_none() {
            db::network_segment::set_vpc_id_and_can_stretch(&actual, txn, vpc.id).await?;
            actual = load_initial_network(txn, segment_id).await?;
        }
        if vpc
            .config
            .network_virtualization_type
            .allocates_svi_for(&actual)
        {
            db::network_segment::allocate_svi_ip(&actual, txn).await?;
        }
        crate::handlers::tenant_prefix_overlap::validate_configured_segment_routing(
            api, txn, vpc.id,
        )
        .await?;
    }
    db::network_segment::reconcile_network_def_for_segment(
        txn,
        name,
        segment_id,
        def,
        &api.instrumentation,
    )
    .await?;
    Ok(false)
}

async fn ensure_initial_network_reverse_zones(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    name: &str,
    domain_id: DomainId,
) -> Result<(), CarbideError> {
    let prefixes =
        db::network_prefix::find_persisted_for_network_definitions(&mut *txn, &[name.to_owned()])
            .await?;
    if !prefixes.is_empty() {
        // A live adopted declaration becomes usable at this commit even if
        // startup fails at a later name. Include its fallback segment and DNS.
        let anchor = ensure_static_assignments_segment(api, txn, Some(domain_id)).await?;
        ensure_segment_and_anchor_zones(txn, prefixes, &anchor).await?;
    }
    Ok(())
}

async fn load_initial_network(
    txn: &mut db::Transaction<'_>,
    id: NetworkSegmentId,
) -> Result<NetworkSegment, CarbideError> {
    db::network_segment::find_by(
        txn.as_mut(),
        ObjectColumnFilter::One(network_segment::IdColumn, &id),
        Default::default(),
    )
    .await?
    .pop()
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "network segment",
        id: id.to_string(),
    })
}

/// Compare declaration-owned config and prefixes. Attachment is checked against
/// the current locked VPC separately; generated fields do not select a winner.
fn initial_network_matches(actual: &NetworkSegment, expected: &NewNetworkSegment) -> bool {
    actual.config.segment_type == expected.segment_type
        && actual.config.subdomain_id == expected.subdomain_id
        && actual.config.mtu == expected.mtu
        && actual.config.allocation_strategy == expected.allocation_strategy
        && actual.config.infer_slaac_eui64_addresses == expected.infer_slaac_eui64_addresses
        && actual.config.ignore_unexpected_devices == expected.ignore_unexpected_devices
        && actual.prefixes.len() == expected.prefixes.len()
        && expected.prefixes.iter().all(|expected| {
            actual.prefixes.iter().any(|actual| {
                actual.prefix.network() == expected.prefix.network()
                    && actual.prefix.prefix() == expected.prefix.prefix()
                    && actual.gateway == expected.gateway
                    && actual.dhcpv6_link_address == expected.dhcpv6_link_address
                    && actual.num_reserved == expected.num_reserved
            })
        })
}

/// A missing VPC named only by a draining replacement can wait. Once its own
/// declaration can be seeded, the usual VPC lookup reports any configuration error.
fn waits_for_admin_replacement(
    target: Option<&ConfiguredAdminVpc>,
    def: &NetworkDefinition,
) -> bool {
    NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin
        && def.vpc_name.is_none()
        && target.is_some_and(|vpc| vpc.wait_for_replacement)
}

/// Before a sibling can use a named VPC, an unsnapshotted Admin segment naming
/// it must pass the same declaration check startup uses when adopting that segment.
async fn configured_admin_target(
    txn: &mut db::Transaction<'_>,
    networks: &HashMap<String, NetworkDefinition>,
    domain_id: DomainId,
) -> Result<Option<ConfiguredAdminVpc>, CarbideError> {
    let Some(target) = db::network_segment::configured_admin_vpc(&mut *txn, networks).await? else {
        return Ok(None);
    };
    for &id in &target.unsaved_segments {
        let actual = load_initial_network(txn, id).await?;
        let name = &actual.config.name;
        let def = networks.get(name).ok_or_else(|| {
            CarbideError::FailedPrecondition(format!(
                "network segment {id} no longer has a matching declaration"
            ))
        })?;
        let expected = NewNetworkSegment::build_from(name, domain_id, def)?;
        // A segment without a snapshot must agree with its explicit VPC even
        // when it already has an attachment. Otherwise its sibling could commit
        // to the existing attachment before startup reaches this declaration.
        let matches_vpc = match actual.config.vpc_id {
            Some(id) => {
                find_configured_vpc(txn, name, &target.name, VpcRowLock::Mutation)
                    .await?
                    .id
                    == id
            }
            None => true,
        };
        if !matches_vpc || !initial_network_matches(&actual, &expected) {
            return Err(CarbideError::FailedPrecondition(format!(
                "network segment `{name}` does not match the startup declaration"
            )));
        }
    }
    Ok(Some(target))
}

/// Refresh the site target under the same routing lock used to save the segment.
/// Another segment and its saved declaration can disappear while the provider runs.
async fn initial_network_transaction(
    api: &Api,
    name_lock: &WorkLock,
    domain_id: DomainId,
    admin_networks: Option<&HashMap<String, NetworkDefinition>>,
) -> Result<(db::Transaction<'static>, Option<ConfiguredAdminVpc>), CarbideError> {
    let mut txn = database_transaction(&api.database_connection).await?;
    // The external Admin FNN seeder waits for DHCP on visible Admin segments
    // before taking routing/VPC locks. A segment created after this read still
    // uses the SVI try-lock; contention returns an error to the caller.
    if admin_networks.is_some() {
        db::machine_interface::lock_all_admin_segments(&mut txn).await?;
    }
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    name_lock.fence_transaction(&mut txn).await?;
    let target = match admin_networks {
        Some(networks) => configured_admin_target(&mut txn, networks, domain_id).await?,
        None => None,
    };
    Ok((txn, target))
}

/// What startup learned about this declaration before asking for a reservation.
struct InitialNetworkAttempt {
    segment: NewNetworkSegment,
    /// A VPC identified by a different Admin attachment can disappear from
    /// the segment list during deletion. A named target is always read afresh.
    inherited_vpc: Option<VpcId>,
}

async fn create_initial_network_individually(
    api: &Api,
    name: &str,
    def: &NetworkDefinition,
    domain_id: DomainId,
    admin_networks: Option<&HashMap<String, NetworkDefinition>>,
) -> Result<(), CarbideError> {
    if !SegmentAllocations::requires_external_preparation(api, def.segment_type.into()) {
        return create_initial_network_in_transaction(api, name, def, domain_id).await;
    }
    let admin_networks = admin_networks
        .filter(|_| NetworkSegmentType::from(def.segment_type) == NetworkSegmentType::Admin);
    let name_lock = lock_initial_network(api, name).await?;
    let cleanup_deadline = tokio::time::Instant::now() + INITIAL_NETWORK_WAIT_TIMEOUT;
    let mut previous_attempt: Option<InitialNetworkAttempt> = None;
    loop {
        let ns = initial_network_phase(api, async {
            let (mut txn, admin_target) =
                initial_network_transaction(api, &name_lock, domain_id, admin_networks).await?;
            if !reconcile_initial_network(
                api,
                &mut txn,
                name,
                def,
                domain_id,
                previous_attempt.as_ref(),
                admin_target.as_ref(),
            )
            .await?
            {
                txn.commit().await?;
                return Ok(None);
            }
            let ns = NewNetworkSegment::build_from(name, domain_id, def)?;
            let (mut ns, _) = configure_segment_vpc(
                &mut txn,
                ns,
                def,
                VpcRowLock::None,
                admin_target.as_ref().map(|vpc| vpc.name.as_str()),
            )
            .await?;
            if ns.segment_type == NetworkSegmentType::Admin
                && let Some(admin) = enabled_admin_fnn(api)
            {
                let AdminVpcTarget::Ready(target) = select_initial_admin_target(
                    &mut txn,
                    ns.vpc_id,
                    None,
                    admin.vpc_vni,
                    previous_attempt
                        .as_ref()
                        .and_then(|attempt| attempt.inherited_vpc),
                )
                .await?
                else {
                    txn.commit().await?;
                    return Ok(None);
                };
                configured_admin_vni(
                    api,
                    admin.vpc_vni,
                    AdminVpcReconciliation::IndependentAttachment,
                )?;
                ns.vpc_id = target;
            }
            validate_segment_persistence(&mut txn, &ns).await?;
            txn.commit().await?;
            // Only an actual Admin attachment can supply an unnamed VPC. Keep that
            // identity while the provider runs in case physical deletion removes it.
            let inherited_vpc = if def.vpc_name.is_none() && admin_target.is_none() {
                ns.vpc_id
            } else {
                None
            };
            Ok(Some(InitialNetworkAttempt {
                segment: ns,
                inherited_vpc,
            }))
        })
        .await?;
        let Some(attempt) = ns else {
            return Ok(());
        };
        let allocations = match SegmentAllocations::prepare_external(api, &attempt.segment).await {
            Ok(allocations) => allocations,
            Err(failure) => {
                if api.cancel_token.is_cancelled() {
                    return Err(failure.into());
                }
                // API creation does not take the startup name lock. A winner
                // may have committed the last eligible value while we prepared.
                match initial_network_phase(api, async {
                    let (mut txn, admin_target) =
                        initial_network_transaction(api, &name_lock, domain_id, admin_networks)
                            .await?;
                    let missing = reconcile_initial_network(
                        api,
                        &mut txn,
                        name,
                        def,
                        domain_id,
                        Some(&attempt),
                        admin_target.as_ref(),
                    )
                    .await?;
                    txn.commit().await?;
                    Ok(missing)
                })
                .await
                {
                    Ok(false) => return Ok(()),
                    Ok(true) => {}
                    Err(recheck_error) => {
                        tracing::warn!(network_segment_name = name, error = %failure.error, %recheck_error,
                            "Could not recheck configured segment after allocation failed");
                        return Err(if api.cancel_token.is_cancelled() {
                            recheck_error
                        } else {
                            failure.into()
                        });
                    }
                }
                wait_for_initial_network_cleanup(
                    api,
                    name,
                    &attempt.segment.id.to_string(),
                    cleanup_deadline,
                    failure,
                )
                .await?;
                previous_attempt = Some(attempt);
                continue;
            }
        };
        let completion = allocations
            .complete(api, async {
                let (mut txn, admin_target) =
                    initial_network_transaction(api, &name_lock, domain_id, admin_networks).await?;
                if !reconcile_initial_network(
                    api,
                    &mut txn,
                    name,
                    def,
                    domain_id,
                    Some(&attempt),
                    admin_target.as_ref(),
                )
                .await?
                {
                    txn.commit().await?;
                    return Ok(false);
                }
                // Other replicas can use this segment after commit, even if a later
                // declaration fails. Resolve its VPC and required FNN SVI together.
                let (mut ns, allocate_svi_ip) = configure_segment_vpc(
                    &mut txn,
                    attempt.segment,
                    def,
                    VpcRowLock::Mutation,
                    admin_target.as_ref().map(|vpc| vpc.name.as_str()),
                )
                .await?;
                if ns.vpc_id.is_none()
                    && attempt.inherited_vpc.is_some()
                    && let Some(admin) = enabled_admin_fnn(api)
                {
                    let AdminVpcTarget::Ready(target) = select_initial_admin_target(
                        &mut txn,
                        None,
                        None,
                        admin.vpc_vni,
                        attempt.inherited_vpc,
                    )
                    .await?
                    else {
                        txn.commit().await?;
                        return Ok(false);
                    };
                    ns.vpc_id = target;
                }
                let created = persist_initial_network_with_dns(
                    api,
                    &mut txn,
                    name,
                    def,
                    ns,
                    &allocations,
                    allocate_svi_ip,
                )
                .await?;
                txn.commit().await?;
                Ok(created)
            })
            .await;
        if !matches!(completion, Ok(true)) {
            allocations.cancel(api).await;
        }
        if completion? {
            tracing::info!(network_segment_name = name, "Created network segment");
        }
        return Ok(());
    }
}

/// Entity-transaction segments have no expiring provider reservation. Retain
/// their ordinary SQL waits even at a site that also seeds external pools.
async fn create_initial_network_in_transaction(
    api: &Api,
    name: &str,
    def: &NetworkDefinition,
    domain_id: DomainId,
) -> Result<(), CarbideError> {
    let mut txn = api.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    if db::network_segment::reconcile_network_def(&mut txn, name, def, &api.instrumentation).await?
    {
        let ns = NewNetworkSegment::build_from(name, domain_id, def)?;
        let (ns, _) = configure_segment_vpc(&mut txn, ns, def, VpcRowLock::None, None).await?;
        let allocations = SegmentAllocations::entity_transaction(&ns);
        let created =
            persist_initial_network_with_dns(api, &mut txn, name, def, ns, &allocations, false)
                .await?;
        txn.commit().await?;
        if created {
            tracing::info!(network_segment_name = name, "Created network segment");
        }
    } else {
        ensure_initial_network_reverse_zones(api, &mut txn, name, domain_id).await?;
        txn.commit().await?;
    }
    Ok(())
}

/// Return false if the old Admin attachment must finish draining. The caller
/// cancels any reservations it prepared before this transaction.
async fn persist_initial_network_with_dns(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    name: &str,
    def: &NetworkDefinition,
    mut ns: NewNetworkSegment,
    allocations: &SegmentAllocations<'_>,
    mut allocate_svi_ip: bool,
) -> Result<bool, CarbideError> {
    if ns.segment_type == NetworkSegmentType::Admin
        && let Some(admin) = enabled_admin_fnn(api)
    {
        let Some(vpc) = resolve_initial_admin_vpc(api, txn, ns.vpc_id, admin).await? else {
            return Ok(false);
        };
        let virtualization_type = vpc.config.network_virtualization_type;
        virtualization_type.ensure_supports_segment(&ns)?;
        ns.vpc_id = Some(vpc.id);
        allocate_svi_ip = virtualization_type.allocates_svi_for(&ns);
    }
    // The reserved anchor must coexist with every independently committed
    // declaration, including underlay prefixes.
    let anchor = ensure_static_assignments_segment(api, txn, ns.subdomain_id).await?;
    let segment =
        persist_initial_network(api, txn, name, def, ns, allocations, allocate_svi_ip).await?;
    if let Some(vpc_id) = segment.config.vpc_id {
        crate::handlers::tenant_prefix_overlap::validate_configured_segment_routing(
            api, txn, vpc_id,
        )
        .await?;
    }
    // Other replicas can see both segments as soon as this transaction commits.
    // Lock and create all their reverse zones in the usual sorted order.
    let prefixes = segment
        .prefixes
        .iter()
        .map(|prefix| prefix.prefix)
        .collect();
    ensure_segment_and_anchor_zones(txn, prefixes, &anchor).await?;
    Ok(true)
}

fn enabled_admin_fnn(api: &Api) -> Option<&crate::cfg::file::AdminFnnConfig> {
    api.runtime_config
        .fnn
        .as_ref()
        .and_then(|fnn| fnn.admin_vpc.as_ref())
        .filter(|admin| admin.enabled)
}

async fn select_initial_admin_target(
    txn: &mut db::Transaction<'_>,
    explicit_vpc_id: Option<VpcId>,
    exclude: Option<NetworkSegmentId>,
    configured_vni: Option<u32>,
    inherited_vpc: Option<VpcId>,
) -> Result<AdminVpcTarget, CarbideError> {
    let mut segments = match db::network_segment::admin(&mut **txn).await {
        Ok(segments) => segments,
        Err(error) if error.is_not_found() => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    if let Some(id) = exclude {
        segments.retain(|segment| segment.id != id);
    }
    let current = configured_admin_vpc_id(
        txn,
        &segments,
        explicit_vpc_id,
        configured_vni.map(|vni| vni as i32),
    )
    .await?;
    match (current, inherited_vpc, configured_vni) {
        (AdminVpcTarget::Ready(None), Some(id), Some(vni)) => Ok(AdminVpcTarget::Ready(
            admin_vpc_with_vni(txn, id, vni as i32).await?,
        )),
        (current, _, _) => Ok(current),
    }
}

/// Resolve the same Admin target for new segments and adopted API winners.
async fn resolve_initial_admin_vpc(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    explicit_vpc_id: Option<VpcId>,
    admin: &crate::cfg::file::AdminFnnConfig,
) -> Result<Option<model::vpc::Vpc>, CarbideError> {
    let configured_vni = configured_admin_vni(
        api,
        admin.vpc_vni,
        AdminVpcReconciliation::IndependentAttachment,
    )?;
    let admin_segments = match db::network_segment::admin(&mut **txn).await {
        Ok(segments) => segments,
        Err(error) if error.is_not_found() => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    reconcile_admin_vpc(
        api,
        txn,
        configured_vni,
        &admin_segments,
        explicit_vpc_id,
        AdminVpcReconciliation::IndependentAttachment,
    )
    .await
}

/// Wait while a different segment might release capacity in the exhausted pool.
/// If cleanup already finished, the next startup can try the allocation again.
async fn wait_for_initial_network_cleanup(
    api: &Api,
    name: &str,
    current_owner: &str,
    cleanup_deadline: tokio::time::Instant,
    failure: SegmentPreparationError<'_>,
) -> Result<(), CarbideError> {
    let error = failure.error;
    let Some(pool) = failure.exhausted_pool else {
        return Err(error);
    };
    if tokio::time::Instant::now() >= cleanup_deadline {
        return Err(error);
    }
    let probe_deadline =
        cleanup_deadline.min(tokio::time::Instant::now() + SEGMENT_COMPLETION_TIMEOUT);
    let pending_cleanup = initial_network_phase_until(api, probe_deadline, async {
        // The read also needs the server-side statement timeout during cancellation.
        let mut txn = database_transaction(&api.database_connection).await?;
        let pending = carbide_resource_pool::cleanup_may_free_capacity(
            &mut txn,
            pool,
            OwnerType::NetworkSegment,
            current_owner,
        )
        .await?;
        txn.commit().await?;
        Ok(pending)
    })
    .await;
    match pending_cleanup {
        Ok(true) => {}
        Ok(false) => return Err(error),
        Err(probe_error) => {
            tracing::warn!(network_segment_name = name, %error, %probe_error,
                "Could not check allocation cleanup after exhaustion");
            return Err(if api.cancel_token.is_cancelled() {
                probe_error
            } else {
                error
            });
        }
    }
    tracing::info!(network_segment_name = name, %error,
        "Waiting for earlier network allocation cleanup before retrying startup");
    let waited = api
        .cancel_token
        .run_until_cancelled(tokio::time::timeout_at(
            cleanup_deadline,
            tokio::time::sleep(INITIAL_NETWORK_CLEANUP_RETRY),
        ))
        .await
        .ok_or_else(|| {
            CarbideError::from(ResourcePoolBackendError::Cancelled {
                operation: "configured network allocation cleanup",
            })
        })?;
    if waited.is_err() || tokio::time::Instant::now() >= cleanup_deadline {
        return Err(error);
    }
    Ok(())
}

async fn configure_segment_vpc(
    txn: &mut db::Transaction<'_>,
    mut ns: NewNetworkSegment,
    def: &NetworkDefinition,
    row_lock: VpcRowLock,
    admin_vpc_name: Option<&str>,
) -> Result<(NewNetworkSegment, bool), CarbideError> {
    let name = &ns.name;
    ns.can_stretch = Some(true);
    let vpc_name = if ns.segment_type == NetworkSegmentType::Admin {
        def.vpc_name.as_deref().or(admin_vpc_name)
    } else {
        def.vpc_name.as_deref()
    };
    let allocate_svi_ip = if let Some(vpc_name) = vpc_name {
        let vpc = find_configured_vpc(txn, name, vpc_name, row_lock).await?;
        let virtualization_type = vpc.config.network_virtualization_type;
        virtualization_type.ensure_supports_segment(&ns)?;
        ns.vpc_id = Some(vpc.id);
        virtualization_type.allocates_svi_for(&ns)
    } else {
        // The target selected before provider preparation may no longer exist.
        // Admin attachment will resolve the implicit VPC in this transaction.
        ns.vpc_id = None;
        false
    };

    Ok((ns, allocate_svi_ip))
}

pub(crate) fn validate_initial_vpcs(
    vpcs: &HashMap<String, VpcDefinition>,
) -> Result<(), model::ConfigValidationError> {
    for (name, definition) in vpcs {
        // Inline overrides are supported only by runtime VPC creation requests.
        if definition.routing_profile_overrides.is_some() {
            return Err(
                model::ConfigValidationError::InitialVpcRoutingProfileOverridesUnsupported {
                    name: name.clone(),
                },
            );
        }
    }
    Ok(())
}

async fn find_configured_vpc(
    txn: &mut db::Transaction<'_>,
    name: &str,
    vpc_name: &str,
    row_lock: VpcRowLock,
) -> Result<model::vpc::Vpc, CarbideError> {
    let mut vpcs = db::vpc::find_by_with_lock(
        txn.as_mut(),
        ObjectColumnFilter::One(db::vpc::NameColumn, &vpc_name),
        row_lock,
    )
    .await?;
    match vpcs.len() {
        1 => Ok(vpcs.remove(0)),
        0 => Err(CarbideError::InvalidArgument(format!(
            "network segment {name} needs VPC {vpc_name}, but no VPC with that name exists"
        ))),
        _ => Err(CarbideError::InvalidArgument(format!(
            "network segment {name} needs VPC {vpc_name}, but multiple VPCs with that name exist"
        ))),
    }
}

/// Creates each configured VPC independently and skips names already present.
/// Earlier commits survive a later failure, so startup can resume next time.
pub(crate) async fn create_initial_vpcs(
    api: &Api,
    vpcs: &HashMap<String, VpcDefinition>,
) -> Result<(), CarbideError> {
    // Validate here as well as during SeedData resolution, before any
    // existing-name shortcut or creation through this entry point.
    validate_initial_vpcs(vpcs).map_err(CarbideError::InvalidConfiguration)?;

    for (name, def) in vpcs.iter().sorted_by_key(|(name, _)| *name) {
        if !db::vpc::find_by_name(&api.database_connection, name)
            .await?
            .is_empty()
        {
            tracing::debug!(vpc_name = %name, "VPC exists");
            continue;
        }
        if def.routing_profile_type.is_some() || def.routing_profile_overrides.is_some() {
            def.network_virtualization_type
                .ensure_supports_routing_profiles()
                .map_err(CarbideError::from)?;
        }
        let new_vpc = NewVpc {
            id: VpcId::new(),
            tenant_organization_id: def
                .organization_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().into()),
            network_virtualization_type: def.network_virtualization_type,
            metadata: Metadata {
                name: name.to_owned(),
                ..Default::default()
            },
            network_security_group_id: None,
            default_nvlink_logical_partition_id: None,
            routing_profile_type: def.routing_profile_type.clone(),
            routing_profile_overrides: def.routing_profile_overrides.clone(),
            power_resource_group: None,
            vni: def.vni,
            slaac_enabled: false,
        };
        if crate::handlers::vpc::create_configured(api, new_vpc).await? {
            tracing::info!(vpc_name = %name, "Created VPC");
        }
    }
    Ok(())
}

/// Return the static-assignments anchor segment, creating it if needed.
/// This segment holds external static IP assignments that don't fall
/// within any managed network prefix. The placeholder prefixes are never
/// handed out by the allocator; they exist because the schema requires
/// segment prefixes and because static assignments can be IPv4 or IPv6.
pub(crate) async fn ensure_static_assignments_segment(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    subdomain_id: Option<carbide_uuid::domain::DomainId>,
) -> Result<model::network_segment::NetworkSegment, CarbideError> {
    let segment_name = network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME;
    match db::network_segment::find_by_name(&mut *txn, segment_name).await {
        Ok(segment) => return Ok(segment),
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error.into()),
    }

    let ns = NewNetworkSegment {
        id: uuid::Uuid::new_v4().into(),
        name: segment_name.to_string(),
        subdomain_id,
        vpc_id: None,
        mtu: 1500,
        prefixes: vec![
            NewNetworkPrefix {
                prefix: STATIC_ASSIGNMENTS_IPV4_PREFIX.parse().unwrap(),
                gateway: None,
                dhcpv6_link_address: None,
                num_reserved: 1,
            },
            NewNetworkPrefix {
                prefix: STATIC_ASSIGNMENTS_IPV6_PREFIX.parse().unwrap(),
                gateway: None,
                dhcpv6_link_address: None,
                num_reserved: 1,
            },
        ],
        vlan_id: None,
        vni: None,
        segment_type: NetworkSegmentType::Underlay,
        can_stretch: Some(false),
        allocation_strategy: model::network_segment::AllocationStrategy::Reserved,
        infer_slaac_eui64_addresses: false,
        ignore_unexpected_devices: false,
    };
    let segment = crate::handlers::network_segment::save_initial_segment(
        api,
        txn,
        ns,
        false,
        &crate::handlers::network_segment::SegmentAllocations::underlay(),
    )
    .await?;
    tracing::info!(
        network_segment_name = segment_name,
        "Saving internal segment for static assignments",
    );

    Ok(segment)
}

pub(crate) async fn update_network_segments_svi_ip(
    db_pool: &Pool<Postgres>,
) -> Result<(), CarbideError> {
    let all_segments = db::network_segment::find_by(
        &mut PgPoolReader::from(db_pool.clone()),
        ObjectColumnFilter::<network_segment::IdColumn>::All,
        model::network_segment::NetworkSegmentSearchConfig::default(),
    )
    .await?;

    let all_segments = all_segments
        .into_iter()
        .filter(|x| x.status.can_stretch.is_some_and(|x| x))
        .collect::<Vec<_>>();

    let all_vpcs_ids = all_segments
        .iter()
        .filter_map(|x| x.config.vpc_id)
        .collect_vec();
    let all_vpcs = db::vpc::find_by(
        db_pool,
        ObjectColumnFilter::List(vpc::IdColumn, &all_vpcs_ids),
    )
    .await?;

    let all_vpcs = all_vpcs
        .iter()
        .map(|x| (x.id, x))
        .collect::<HashMap<_, _>>();

    // Allocate SVI IP for the segments attached to a FNN VPC.
    for segment in all_segments {
        let Some(vpc_id) = segment.config.vpc_id else {
            continue;
        };

        let Some(vpc) = all_vpcs.get(&vpc_id) else {
            continue;
        };

        // SVI IP is needed only for FNN.
        if vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn {
            continue;
        }

        // Already SVI IP is allocated for every prefix. Prefixless segments
        // still fall through so allocate_svi_ip reports the invalid state.
        if !segment.prefixes.is_empty() && segment.prefixes.iter().all(|x| x.svi_ip.is_some()) {
            continue;
        }

        // A separate assignment can be finishing for each missing family.
        // Allow one wait per missing SVI; repeated traffic must not keep
        // startup retrying this segment indefinitely.
        let mut waits_left = segment
            .prefixes
            .iter()
            .filter(|p| p.svi_ip.is_none())
            .count();
        loop {
            let mut txn = db_pool.txn_begin().await?;
            let allocation = async {
                if segment.config.segment_type != NetworkSegmentType::Tenant {
                    db::machine_interface::lock_network_segments_exclusive(&mut txn, &[segment.id])
                        .await?;
                }
                db::network_segment::allocate_svi_ip(&segment, &mut txn).await
            }
            .await;
            match allocation {
                Ok(_) => {
                    txn.commit().await?;
                    break;
                }
                Err(db::DatabaseError::SviAddressBusy(address)) if waits_left > 0 => {
                    // A manual assignment can still roll back. Release the
                    // segment and any prefix rows before waiting for it, then
                    // let a fresh transaction check both owners again.
                    txn.rollback().await?;
                    waits_left -= 1;
                    let mut waiter = db_pool.txn_begin().await?;
                    let waited =
                        db::network_segment::lock_static_assignment_address(&mut waiter, address)
                            .await;
                    waiter.rollback().await?;
                    if let Err(error) = waited {
                        tracing::error!(network_segment_id = %segment.id, %address, %error,
                            "Failed to wait for a static assignment during SVI backfill");
                        break;
                    }
                }
                Err(error) => {
                    tracing::error!(network_segment_id = %segment.id, %error, "Failed to update SVI IP");
                    txn.rollback().await?;
                    break;
                }
            }
        }
    }

    Ok(())
}

pub(crate) async fn store_initial_dpu_agent_upgrade_policy(
    db_pool: &Pool<Postgres>,
    initial_dpu_agent_upgrade_policy: Option<AgentUpgradePolicyChoice>,
) -> Result<(), CarbideError> {
    let mut txn = db_pool.txn_begin().await?;
    let initial_policy: AgentUpgradePolicy = initial_dpu_agent_upgrade_policy
        .unwrap_or(AgentUpgradePolicyChoice::UpDown)
        .into();
    let current_policy = dpu_agent_upgrade_policy::get(&mut txn).await?;
    // Only set if the very first time, it's the initial policy
    if current_policy.is_none() {
        dpu_agent_upgrade_policy::set(&mut txn, initial_policy).await?;
        tracing::debug!(
            %initial_policy,
            "Initialized DPU agent upgrade policy"
        );
    }
    txn.commit().await?;

    Ok(())
}

/// Run global Admin reconciliation in fixtures without configured network declarations.
#[cfg(test)]
pub(crate) async fn create_admin_vpc(api: &Api, vpc_vni: Option<u32>) -> Result<(), CarbideError> {
    create_configured_admin_vpc(api, vpc_vni, None).await
}

/// Attach existing Admin segments to the site's VPC after configured network seeding.
pub(crate) async fn create_configured_admin_vpc(
    api: &Api,
    vpc_vni: Option<u32>,
    networks: Option<&HashMap<String, NetworkDefinition>>,
) -> Result<(), CarbideError> {
    let purpose = AdminVpcReconciliation::Startup { networks };
    let configured_vni = configured_admin_vni(api, vpc_vni, purpose)?;
    let mut txn = api.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    let admin_segments = match db::network_segment::admin(&mut txn).await {
        Ok(segments) => segments,
        Err(error) if error.is_not_found() => {
            // DBDelete can remove the last Admin between seeding and this pass.
            let Some(networks) = networks else {
                return Err(error.into());
            };
            if db::network_segment::pending_admin_vpc_names(&mut *txn, networks, false)
                .await?
                .is_empty()
            {
                return Err(error.into());
            }
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    if admin_segments
        .iter()
        .any(|segment| !segment.is_marked_as_deleted())
        && let Some(vpc) = reconcile_admin_vpc(
            api,
            &mut txn,
            configured_vni,
            &admin_segments,
            None,
            purpose,
        )
        .await?
    {
        // Target selection already checked every live attachment. Other live
        // segments can now join that VPC without touching a retiring segment.
        for segment in admin_segments
            .iter()
            .filter(|segment| !segment.is_marked_as_deleted() && segment.config.vpc_id.is_none())
        {
            db::network_segment::set_vpc_id_and_can_stretch(segment, &mut txn, vpc.id).await?;
        }
    }
    crate::handlers::tenant_prefix_overlap::validate_retained_state_in_transaction(api, &mut txn)
        .await?;
    txn.commit().await?;
    Ok(())
}

/// Validate the configured Admin VNI and inline policy before database reads.
fn configured_admin_vni(
    api: &Api,
    vpc_vni: Option<u32>,
    purpose: AdminVpcReconciliation<'_>,
) -> Result<i32, CarbideError> {
    let Some(vpc_vni) = vpc_vni else {
        return Err(CarbideError::internal(
            "no VNI is configured for admin VPC".to_string(),
        ));
    };

    // Resolve the policy with the VNI reconciliation will store before changing VPCs or segments.
    if let Some(admin) = api
        .runtime_config
        .fnn
        .as_ref()
        .and_then(|fnn| fnn.admin_vpc.as_ref())
        .filter(|admin| admin.enabled)
    {
        admin
            .routing_profile
            .to_rpc(Some(vpc_vni))
            .map_err(|error| CarbideError::FailedPrecondition(error.to_string()))?;
    }

    // Keep the VNI settings accepted by Integrated startup. New independent
    // attachments must fit the 24-bit field before committing a segment.
    if matches!(purpose, AdminVpcReconciliation::IndependentAttachment)
        && !(1..=0x00ff_ffff).contains(&vpc_vni)
    {
        return Err(CarbideError::InvalidArgument(format!(
            "configured admin VPC VNI `{vpc_vni}` must be between 1 and 16777215"
        )));
    }
    Ok(vpc_vni as i32)
}

#[derive(Clone, Copy)]
enum AdminVpcReconciliation<'a> {
    Startup {
        networks: Option<&'a HashMap<String, NetworkDefinition>>,
    },
    IndependentAttachment,
}

/// A ready site can reuse its chosen VPC or create its first implicit VPC.
enum AdminVpcTarget {
    Ready(Option<VpcId>),
    WaitForDrain,
}

/// Live attachments establish the site's VPC. A retiring attachment keeps its
/// resources until deletion, so defer a change to another VPC until the next startup.
async fn configured_admin_vpc_id(
    txn: &mut db::Transaction<'_>,
    admin_segments: &[NetworkSegment],
    explicit_vpc_id: Option<VpcId>,
    configured_vni: Option<i32>,
) -> Result<AdminVpcTarget, CarbideError> {
    let attached_admin_vpc_ids = admin_segments
        .iter()
        .filter(|segment| !segment.is_marked_as_deleted())
        .filter_map(|segment| segment.config.vpc_id)
        .unique()
        .collect_vec();
    if let Some(explicit) = explicit_vpc_id
        && attached_admin_vpc_ids.iter().any(|id| *id != explicit)
    {
        return Err(CarbideError::InvalidArgument(format!(
            "configured admin VPC {explicit} conflicts with an attached admin VPC"
        )));
    }
    let mut target = match attached_admin_vpc_ids.as_slice() {
        [id] => Some(*id),
        [] => explicit_vpc_id,
        _ => {
            return Err(CarbideError::internal(format!(
                "admin network segments are attached to multiple VPCs: {}",
                attached_admin_vpc_ids.iter().join(", ")
            )));
        }
    };
    let retiring = admin_segments
        .iter()
        .filter(|segment| segment.is_marked_as_deleted())
        .filter_map(|segment| segment.config.vpc_id)
        .unique()
        .collect_vec();
    // During a rename, the draining segment can be the site's last attachment.
    // The Integrated batch lets global startup update that VPC's VNI. A segment
    // committed independently must already agree with the site's configured VNI.
    if target.is_none()
        && let [id] = retiring.as_slice()
    {
        target = match configured_vni {
            Some(vni) => admin_vpc_with_vni(txn, *id, vni).await?,
            None => Some(*id),
        };
    }
    if retiring.iter().any(|id| Some(*id) != target) {
        tracing::info!(
            ?retiring,
            "Deferring Admin VPC selection until segment deletion finishes"
        );
        return Ok(AdminVpcTarget::WaitForDrain);
    }
    Ok(AdminVpcTarget::Ready(target))
}

/// Reuse a VPC identified by an Admin attachment only if it still carries the site's VNI.
async fn admin_vpc_with_vni(
    txn: &mut db::Transaction<'_>,
    id: VpcId,
    vni: i32,
) -> Result<Option<VpcId>, CarbideError> {
    let vpc = db::vpc::find_by_with_lock(
        txn,
        ObjectColumnFilter::One(vpc::IdColumn, &id),
        VpcRowLock::Mutation,
    )
    .await?
    .pop();
    Ok(vpc
        .filter(|vpc| vpc.status.vni == Some(vni))
        .map(|vpc| vpc.id))
}

/// Reconcile the selected Admin VPC and VNI. Independent attachments must also
/// preserve pooled ownership and validate routing before their own commit.
async fn reconcile_admin_vpc(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    configured_vni: i32,
    admin_segments: &[model::network_segment::NetworkSegment],
    explicit_vpc_id: Option<VpcId>,
    purpose: AdminVpcReconciliation<'_>,
) -> Result<Option<model::vpc::Vpc>, CarbideError> {
    // Global startup can update the VNI on the site's last attached VPC.
    // A segment saved independently still has to match the configured VNI first.
    let required_vni = match purpose {
        AdminVpcReconciliation::Startup { .. } => None,
        AdminVpcReconciliation::IndependentAttachment => Some(configured_vni),
    };
    let AdminVpcTarget::Ready(target) =
        configured_admin_vpc_id(txn, admin_segments, explicit_vpc_id, required_vni).await?
    else {
        return Ok(None);
    };
    // If seeding deferred a named Admin segment, the global pass cannot use an
    // unrelated retiring VPC or create an implicit VPC for its unassigned siblings.
    let pending_targets = if let AdminVpcReconciliation::Startup {
        networks: Some(networks),
    } = purpose
        && !admin_segments
            .iter()
            .any(|segment| !segment.is_marked_as_deleted() && segment.config.vpc_id.is_some())
    {
        db::network_segment::pending_admin_vpc_names(
            &mut *txn,
            networks,
            SegmentAllocations::requires_external_preparation(api, NetworkSegmentType::Admin),
        )
        .await?
    } else {
        Vec::new()
    };
    if let Some(id) = target {
        // VPC mutation and deletion both lock the VPC before checking its pool assignments.
        let mut existing_vpc = db::vpc::find_by_with_lock(
            txn,
            ObjectColumnFilter::One(vpc::IdColumn, &id),
            VpcRowLock::Mutation,
        )
        .await?
        .pop()
        .ok_or_else(|| {
            CarbideError::internal(format!("admin network segment references missing VPC {id}"))
        })?;
        if pending_targets
            .iter()
            .any(|name| name != &existing_vpc.metadata.name)
        {
            return Ok(None);
        }
        if matches!(purpose, AdminVpcReconciliation::IndependentAttachment)
            && existing_vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn
        {
            return Err(CarbideError::FailedPrecondition(
                "configured admin VPC must use FNN virtualization".to_string(),
            ));
        }
        let existing_vni = existing_vpc.status.vni;
        // Global startup has historically updated the VPC while retaining its old pool reservation.
        // Changes to that ownership contract are tracked in https://github.com/dsx-ai-factory/infra-controller/issues/9901.
        if matches!(purpose, AdminVpcReconciliation::IndependentAttachment)
            && existing_vni != Some(configured_vni)
        {
            for pool in [
                &api.common_pools.ethernet.pool_vpc_vni,
                &api.common_pools.ethernet.pool_external_vpc_vni,
            ] {
                if let Some(owned) = crate::handlers::vpc::find_owned_vni(
                    api,
                    txn,
                    pool,
                    &existing_vpc.id.to_string(),
                )
                .await?
                    && *owned.value() != configured_vni
                {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "admin VPC `{}` owns pooled VNI `{}`; cannot replace it with configured VNI `{configured_vni}`",
                        existing_vpc.id,
                        owned.value()
                    )));
                }
            }
        }
        if existing_vni != Some(configured_vni) || existing_vpc.config.vni != Some(configured_vni) {
            if let Some(conflicting_vpc) = db::vpc::find_by_vni(&mut *txn, configured_vni)
                .await?
                .into_iter()
                .find(|vpc| vpc.id != existing_vpc.id)
            {
                return Err(CarbideError::internal(format!(
                    "configured admin VPC VNI {configured_vni} is already used by VPC {}, but admin network segments are attached to VPC {}",
                    conflicting_vpc.id, existing_vpc.id
                )));
            }

            existing_vpc = db::vpc::set_vni(&existing_vpc, &mut *txn, configured_vni).await?;
            // An independently committed Admin segment can reconcile this VNI
            // before the global setup pass. Check existing routing as well.
            if matches!(purpose, AdminVpcReconciliation::IndependentAttachment) {
                crate::handlers::tenant_prefix_overlap::validate_retained_state_in_transaction(
                    api, txn,
                )
                .await?;
            }
            tracing::info!(
                vpc_id = %existing_vpc.id,
                previous_vni = ?existing_vni,
                configured_vni,
                "Saving admin VPC VNI from FNN config"
            );
        }

        return Ok(Some(existing_vpc));
    }

    // DBDelete may have removed the retiring attachment since the batch deferred
    // its replacement. Let that declaration establish its VPC on the next pass.
    if !pending_targets.is_empty() {
        return Ok(None);
    }
    // First-time implicit seeding must not adopt a tenant occupying the VNI.
    if let Some(conflicting_vpc) = db::vpc::find_by_vni(&mut *txn, configured_vni).await?.pop() {
        return Err(CarbideError::internal(format!(
            "configured admin VPC VNI {configured_vni} is already used by VPC {}, but no admin VPC is attached to admin network segments",
            conflicting_vpc.id
        )));
    }

    // Let's create admin vpc.
    let admin_vpc = NewVpc {
        id: uuid::Uuid::new_v4().into(),
        vni: Some(configured_vni),
        tenant_organization_id: "carbide_internal".to_string(),
        // For consistency, but admin routing profile is defined in-line in the
        // FNN config.
        routing_profile_type: None, // It's purely informational.  Admin profile is pulled from an inline-config and not tied to a name or ID.
        routing_profile_overrides: None,
        power_resource_group: None,
        slaac_enabled: false,
        network_security_group_id: None,
        default_nvlink_logical_partition_id: None,
        network_virtualization_type: carbide_network::virtualization::VpcVirtualizationType::Fnn,
        metadata: Metadata {
            name: "admin".to_string(),
            labels: HashMap::from([("kind".to_string(), "admin".to_string())]),
            ..Metadata::default()
        },
    };

    let vpc = db::vpc::persist(
        admin_vpc,
        VpcStatus {
            vni: Some(configured_vni),
        },
        &mut *txn,
    )
    .await?;

    Ok(Some(vpc))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};
    use chrono::Utc;

    use super::*;

    struct DomainSelectionCase {
        domains: Vec<Domain>,
        configured_domain_name: Option<&'static str>,
    }

    fn domain_id(id: u128) -> DomainId {
        uuid::Uuid::from_u128(id).into()
    }

    fn domain(id: u128, name: &str) -> Domain {
        let timestamp = Utc::now();
        Domain {
            id: domain_id(id),
            name: name.to_string(),
            default_ttl: None,
            created: timestamp,
            updated: timestamp,
            deleted: None,
            soa: None,
            metadata: None,
        }
    }

    #[test]
    fn initial_network_domain_selection_distinguishes_forward_and_reverse_domains() {
        // Reverse zones share the `domains` table, but only a forward domain
        // may become the parent for configured initial network segments.
        check_values(
            [
                Check {
                    scenario: "no domains are available",
                    input: DomainSelectionCase {
                        domains: vec![],
                        configured_domain_name: None,
                    },
                    expect: InitialNetworkDomainSelection::NoForwardDomain,
                },
                Check {
                    scenario: "the configured domain wins among multiple forward domains",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "legacy.example"),
                            domain(2, "0.20.172.IN-ADDR.ARPA."),
                            domain(3, "site.example"),
                        ],
                        configured_domain_name: Some("site.example"),
                    },
                    expect: InitialNetworkDomainSelection::Selected(domain_id(3)),
                },
                Check {
                    scenario: "a renamed configured domain falls back to the sole forward domain",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "renamed.example"),
                            domain(2, "0.20.172.in-addr.arpa"),
                        ],
                        configured_domain_name: Some("site.example"),
                    },
                    expect: InitialNetworkDomainSelection::Selected(domain_id(1)),
                },
                Check {
                    scenario: "an API-created domain works without initial_domain_name",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "api-created.example"),
                            domain(2, "0.20.172.in-addr.arpa"),
                            domain(3, "0.0.ip6.arpa"),
                        ],
                        configured_domain_name: None,
                    },
                    expect: InitialNetworkDomainSelection::Selected(domain_id(1)),
                },
                Check {
                    scenario: "reverse domains alone do not become the forward domain",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "0.20.172.in-addr.arpa"),
                            domain(2, "0.0.ip6.arpa."),
                        ],
                        configured_domain_name: None,
                    },
                    expect: InitialNetworkDomainSelection::NoForwardDomain,
                },
                Check {
                    scenario: "a configured reverse domain does not override the forward domain",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "site.example"),
                            domain(2, "0.20.172.in-addr.arpa"),
                        ],
                        configured_domain_name: Some("0.20.172.in-addr.arpa"),
                    },
                    expect: InitialNetworkDomainSelection::Selected(domain_id(1)),
                },
                Check {
                    scenario: "multiple forward domains without a configured match are ambiguous",
                    input: DomainSelectionCase {
                        domains: vec![
                            domain(1, "one.example"),
                            domain(2, "two.example"),
                            domain(3, "0.20.172.in-addr.arpa"),
                        ],
                        configured_domain_name: None,
                    },
                    expect: InitialNetworkDomainSelection::Ambiguous(vec![
                        "one.example".to_string(),
                        "two.example".to_string(),
                    ]),
                },
                Check {
                    scenario: "duplicate configured domains are ambiguous",
                    input: DomainSelectionCase {
                        domains: vec![domain(1, "site.example"), domain(2, "site.example")],
                        configured_domain_name: Some("site.example"),
                    },
                    expect: InitialNetworkDomainSelection::Ambiguous(vec![
                        "site.example".to_string(),
                        "site.example".to_string(),
                    ]),
                },
            ],
            |DomainSelectionCase {
                 domains,
                 configured_domain_name,
             }| { select_initial_network_domain(&domains, configured_domain_name) },
        );
    }
}
