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

use carbide_uuid::DbTable;
use carbide_uuid::extension_service::ExtensionServiceId;
use carbide_uuid::machine::DpuMachineId;
use config_version::{ConfigVersion, ConfigVersionChange};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::extension_service::{
    ExtensionService, ExtensionServiceChainSelector, ExtensionServiceDeploymentType,
    ExtensionServiceInterfaceMac, ExtensionServiceLifecycleState, ExtensionServiceObservability,
    ExtensionServiceSnapshot, ExtensionServiceType, ExtensionServiceVersionInfo,
    ServiceVpcInterfaceRequirement,
};
use model::tenant::TenantOrganizationId;
use sqlx::PgConnection;

use crate::db_read::{AsDbReader, DbReader};
use crate::{
    ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult, Transaction,
};

const SQL_VIOLATION_INTERFACE_MAC_ALREADY_ASSIGNED: &str = "extension_service_interface_macs_pkey";
const SQL_VIOLATION_INTERFACE_MAC_ADDRESS_COLLISION: &str =
    "extension_service_interface_macs_mac_address_key";
const SQL_VIOLATION_INTERFACE_MAC_SERVICE_NOT_FOUND: &str =
    "extension_service_interface_macs_service_id_fkey";

/// Changes one DPU's chain eligibility without replacing sibling exclusions.
#[derive(Debug, Clone, Copy)]
pub enum ServiceVpcChainExclusion {
    /// Prevent the chain from selecting this DPU.
    Exclude,
    /// Remove this DPU's exclusion after the caller validates activation.
    Allow,
}

/// Rejects an exclusion update when selector presence or version no longer matches, or creation
/// cannot acquire the service's foreign-key lock without waiting. These cases share this rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainSelectorNotCurrent;

/// Reads retained chain exclusions in interface and slot order for registration repair.
/// An absent row represents an empty exclusion set without a configuration version.
pub async fn find_chain_selectors(
    db: impl DbReader<'_>,
    service_id: ExtensionServiceId,
) -> DatabaseResult<Vec<ExtensionServiceChainSelector>> {
    let query = "SELECT service_id, interface_ordinal, slot, excluded_dpu_ids, version
                 FROM extension_service_chain_selectors
                 WHERE service_id = $1
                 ORDER BY interface_ordinal, slot";
    sqlx::query_as(query)
        .bind(service_id)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Selects shared selector validation or exclusive exclusion updates before acquiring row locks.
#[derive(Debug, Clone, Copy)]
pub enum ChainSelectorLock {
    /// Allows concurrent selector readers while blocking changes through the transaction's end.
    Shared,
    /// Takes `FOR UPDATE` when the transaction may change selector exclusions.
    Exclusive,
}

/// Locks retained selector rows in service, interface, and slot order so independent hosts
/// cannot retain opposite subsets while validating final attachment cleanup.
/// Callers must acquire their Instance, host, and DPU row locks before this read.
/// Transactions that may change selectors must request `Exclusive` from their first selector
/// read; `Shared` callers must not update selectors later in the transaction.
pub async fn find_chain_selectors_with_lock(
    txn: &mut PgConnection,
    service_ids: &[ExtensionServiceId],
    lock: ChainSelectorLock,
) -> DatabaseResult<Vec<ExtensionServiceChainSelector>> {
    let lock_clause = match lock {
        ChainSelectorLock::Shared => "FOR SHARE",
        ChainSelectorLock::Exclusive => "FOR UPDATE",
    };
    // Use one ordered statement before eligibility checks can skip an attachment midway.
    let mut query = sqlx::QueryBuilder::new(
        "SELECT service_id, interface_ordinal, slot, excluded_dpu_ids, version
         FROM extension_service_chain_selectors
         WHERE service_id = ANY(",
    );
    query.push_bind(service_ids);
    query.push(") ORDER BY service_id, interface_ordinal, slot ");
    query.push(lock_clause);
    query
        .build_query_as()
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query.sql(), error))
}

/// Changes one DPU exclusion at the expected version while preserving other DPUs.
///
/// Callers must serialize attachment/configuration validation and this exclusion
/// update with concurrent attachment/configuration changes in the same transaction.
/// Commit before changing Kubernetes resources.
///
/// `expected_version = None` creates only an absent row. `Some` updates only a matching existing
/// row. Creation returns `NotApplied` for an absent or busy service rather than waiting for its
/// foreign-key lock after Instance locks. Repeated membership requests retain the version;
/// membership changes advance it. Empty rows remain for version fencing. An unmet presence or
/// version precondition returns `NotApplied`; database failures remain errors. Interface ordinals
/// and slots above `i32::MAX` return an invalid-argument error.
pub async fn try_update_chain_exclusion(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    interface_ordinal: u32,
    slot: u32,
    dpu_id: DpuMachineId,
    expected_version: Option<ConfigVersion>,
    change: ServiceVpcChainExclusion,
) -> DatabaseResult<ConditionalWrite<ExtensionServiceChainSelector, ChainSelectorNotCurrent>> {
    // Reject values that cannot represent the persisted selector identity.
    let interface_ordinal = i32::try_from(interface_ordinal).map_err(|_| {
        DatabaseError::InvalidArgument(
            "interface ordinal exceeds the database representation".into(),
        )
    })?;
    let slot = i32::try_from(slot).map_err(|_| {
        DatabaseError::InvalidArgument(
            "service VPC slot exceeds the database representation".into(),
        )
    })?;
    let exclude = matches!(change, ServiceVpcChainExclusion::Exclude);

    // Creation cannot replace a selector committed by another activation or retirement.
    let Some(expected_version) = expected_version else {
        // Instance config updates lock services first, so creation must not wait for a service
        // foreign-key lock while a controller or release transaction retains its Instance lock.
        let service_query = "SELECT id FROM extension_services WHERE id = $1
                             FOR KEY SHARE SKIP LOCKED";
        let service: Option<ExtensionServiceId> = sqlx::query_scalar(service_query)
            .bind(service_id)
            .fetch_optional(&mut *txn)
            .await
            .map_err(|error| DatabaseError::query(service_query, error))?;
        if service.is_none() {
            return Ok(ConditionalWrite::NotApplied(ChainSelectorNotCurrent));
        }
        let excluded_dpu_ids = if exclude { vec![dpu_id] } else { Vec::new() };
        let query = "INSERT INTO extension_service_chain_selectors
                         (service_id, interface_ordinal, slot, excluded_dpu_ids, version)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (service_id, interface_ordinal, slot) DO NOTHING
                     RETURNING service_id, interface_ordinal, slot, excluded_dpu_ids, version";
        let inserted = sqlx::query_as(query)
            .bind(service_id)
            .bind(interface_ordinal)
            .bind(slot)
            .bind(excluded_dpu_ids)
            .bind(ConfigVersion::initial())
            .fetch_optional(txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
        return Ok(match inserted {
            Some(inserted) => ConditionalWrite::Applied(inserted),
            None => ConditionalWrite::NotApplied(ChainSelectorNotCurrent),
        });
    };

    // Change only this DPU's membership, retaining the version for idempotent retries.
    let query = "UPDATE extension_service_chain_selectors
                 SET excluded_dpu_ids = CASE
                     WHEN $6 AND NOT ($4 = ANY(excluded_dpu_ids))
                         THEN array_append(excluded_dpu_ids, $4)
                     WHEN NOT $6 THEN array_remove(excluded_dpu_ids, $4)
                     ELSE excluded_dpu_ids
                 END,
                 version = CASE
                     WHEN ($4 = ANY(excluded_dpu_ids)) = $6 THEN version ELSE $7
                 END
                 WHERE service_id = $1 AND interface_ordinal = $2 AND slot = $3
                     AND version = $5
                 RETURNING service_id, interface_ordinal, slot, excluded_dpu_ids, version";
    let updated = sqlx::query_as(query)
        .bind(service_id)
        .bind(interface_ordinal)
        .bind(slot)
        .bind(dpu_id)
        .bind(expected_version)
        .bind(exclude)
        .bind(expected_version.increment())
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(match updated {
        Some(updated) => ConditionalWrite::Applied(updated),
        None => ConditionalWrite::NotApplied(ChainSelectorNotCurrent),
    })
}

/// Reports MAC assignment outcomes that registration must handle differently.
#[derive(Debug, thiserror::Error)]
pub enum InsertExtensionServiceInterfaceMacError {
    /// The service already owns a MAC at this interface position.
    #[error("extension service {service_id} already has a MAC for interface {interface_ordinal}")]
    ExistingAssignment {
        /// Service that owns the existing assignment.
        service_id: ExtensionServiceId,
        /// Zero-based interface position that is already assigned.
        interface_ordinal: u32,
    },
    /// Another service interface already owns this MAC.
    #[error("extension service interface MAC {mac_address} is already assigned")]
    MacAddressCollision {
        /// MAC that collided with an existing assignment.
        mac_address: mac_address::MacAddress,
    },
    /// The assignment refers to a service that does not exist.
    #[error("extension service {service_id} does not exist")]
    ServiceNotFound {
        /// Missing service referenced by the assignment.
        service_id: ExtensionServiceId,
    },
    /// The interface position cannot fit in the database integer column.
    #[error("interface ordinal {0} exceeds the database representation")]
    InvalidInterfaceOrdinal(u32),
    /// The database operation failed for another reason.
    #[error(transparent)]
    Database(#[from] DatabaseError),
}

/// Reads a service's stable interface MAC assignments in ordinal order.
pub async fn find_interface_macs(
    conn: impl DbReader<'_>,
    service_id: ExtensionServiceId,
) -> DatabaseResult<Vec<ExtensionServiceInterfaceMac>> {
    let query = "SELECT service_id, interface_ordinal, mac_address
                 FROM extension_service_interface_macs
                 WHERE service_id = $1
                 ORDER BY interface_ordinal";
    let rows = sqlx::query_as::<_, (ExtensionServiceId, i32, mac_address::MacAddress)>(query)
        .bind(service_id)
        .fetch_all(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    rows.into_iter()
        .map(|(service_id, interface_ordinal, mac_address)| {
            Ok(ExtensionServiceInterfaceMac {
                service_id,
                interface_ordinal: interface_ordinal.try_into().map_err(|_| {
                    DatabaseError::InvalidArgument(format!(
                        "stored extension-service interface ordinal {interface_ordinal} is negative"
                    ))
                })?,
                mac_address,
            })
        })
        .collect()
}

/// Inserts one stable service-interface MAC without replacing existing identity.
///
/// The insert runs in a savepoint so an expected identity conflict does not
/// abort the caller's transaction before it can reuse or retry the assignment.
pub async fn insert_interface_mac(
    txn: &mut PgConnection,
    assignment: ExtensionServiceInterfaceMac,
) -> Result<(), InsertExtensionServiceInterfaceMacError> {
    let interface_ordinal = i32::try_from(assignment.interface_ordinal).map_err(|_| {
        InsertExtensionServiceInterfaceMacError::InvalidInterfaceOrdinal(
            assignment.interface_ordinal,
        )
    })?;
    let query = "INSERT INTO extension_service_interface_macs
                 (service_id, interface_ordinal, mac_address)
                 VALUES ($1, $2, $3)";
    let mut attempt = Transaction::begin_inner(txn).await?;
    let result = sqlx::query(query)
        .bind(assignment.service_id)
        .bind(interface_ordinal)
        .bind(assignment.mac_address)
        .execute(attempt.as_pgconn())
        .await;

    if let Err(error) = result {
        // Classify the failed statement before rolling back its savepoint. The
        // rollback restores the outer transaction for the caller's next step.
        let classified = {
            // Named constraints tell registration whether to reuse an assignment,
            // retry a MAC collision, or report a missing service.
            let constraint = error
                .as_database_error()
                .and_then(|database_error| database_error.constraint())
                .map(str::to_owned);
            match constraint.as_deref() {
                Some(SQL_VIOLATION_INTERFACE_MAC_ALREADY_ASSIGNED) => {
                    InsertExtensionServiceInterfaceMacError::ExistingAssignment {
                        service_id: assignment.service_id,
                        interface_ordinal: assignment.interface_ordinal,
                    }
                }
                Some(SQL_VIOLATION_INTERFACE_MAC_ADDRESS_COLLISION) => {
                    InsertExtensionServiceInterfaceMacError::MacAddressCollision {
                        mac_address: assignment.mac_address,
                    }
                }
                Some(SQL_VIOLATION_INTERFACE_MAC_SERVICE_NOT_FOUND) => {
                    InsertExtensionServiceInterfaceMacError::ServiceNotFound {
                        service_id: assignment.service_id,
                    }
                }
                _ => DatabaseError::query(query, error).into(),
            }
        };
        attempt.rollback().await?;
        return Err(classified);
    }

    attempt.commit().await?;
    Ok(())
}

/// Deletes and returns every stable interface MAC owned by a service.
pub async fn delete_interface_macs(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
) -> DatabaseResult<Vec<ExtensionServiceInterfaceMac>> {
    let query = "DELETE FROM extension_service_interface_macs
                 WHERE service_id = $1
                 RETURNING service_id, interface_ordinal, mac_address";
    let rows = sqlx::query_as::<_, (ExtensionServiceId, i32, mac_address::MacAddress)>(query)
        .bind(service_id)
        .fetch_all(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    rows.into_iter()
        .map(|(service_id, interface_ordinal, mac_address)| {
            Ok(ExtensionServiceInterfaceMac {
                service_id,
                interface_ordinal: interface_ordinal.try_into().map_err(|_| {
                    DatabaseError::InvalidArgument(format!(
                        "stored extension-service interface ordinal {interface_ordinal} is negative"
                    ))
                })?,
                mac_address,
            })
        })
        .collect()
}

/// Creates a new extension service and creates its initial extension service version.
/// It enforces a unique `(tenant_organization_id, name)` combination.
///
/// # Parameters
/// * `txn`                    - A reference to an active DB transaction
/// * `service_type`           - The type of the extension service
/// * `deployment_type`        - Deployment at creation or through instance attachment; cannot be changed
/// * `service_name`           - The name of the extension service
/// * `description`            - The description of the extension service
/// * `service_vpc_interfaces` - Service-facing interface requirements
/// * `data`                   - Data of the initial version of the extension service
/// * `dpf_service_id`         - DPUService service ID, only for DPF Helm services
/// * `observability`          - Observability config for the extension service
/// * `has_credential`         - Whether the initial extension service version has a credential
///   stored in the vault
#[allow(clippy::too_many_arguments)]
pub async fn create(
    txn: &mut PgConnection,
    version: ConfigVersion,
    service_id: &ExtensionServiceId,
    service_type: &ExtensionServiceType,
    deployment_type: ExtensionServiceDeploymentType,
    dpu_target: Option<model::extension_service::DpuTarget>,
    service_name: &str,
    tenant_organization_id: &TenantOrganizationId,
    description: Option<&str>,
    service_vpc_interfaces: &[ServiceVpcInterfaceRequirement],
    data: &str,
    dpf_service_id: Option<&str>,
    observability: Option<ExtensionServiceObservability>,
    has_credential: bool,
) -> Result<(ExtensionService, ExtensionServiceVersionInfo), DatabaseError> {
    let initial_version_ctr = 1;
    let initial_controller_state = match service_type {
        ExtensionServiceType::KubernetesPod => ExtensionServiceLifecycleState::Ready,
        ExtensionServiceType::DpfHelmChart => ExtensionServiceLifecycleState::Creating,
    };
    // This version belongs solely to the asynchronous controller.  It must
    // not be derived from the API-visible service version counter.
    let initial_controller_state_version = ConfigVersion::initial();

    // Reserve the chart-provided DPF identity before inserting its owner.
    if matches!(service_type, ExtensionServiceType::DpfHelmChart)
        && let Some(dpf_service_id) = dpf_service_id
    {
        ensure_dpf_service_id_unique(txn, dpf_service_id).await?;
    }

    // First create the extension service record
    let service_query = "INSERT INTO extension_services
            (id, type, deployment_type, name, description, tenant_organization_id, version_ctr,
             controller_state, controller_state_version, dpu_target, service_vpc_interfaces)
            VALUES ($1, $2::varchar, $3::varchar, $4::varchar, $5::varchar, $6::varchar,
                    $7::integer, $8::jsonb, $9::varchar, $10, $11::jsonb)
            RETURNING id, type, deployment_type, dpu_target, name, description, tenant_organization_id, version_ctr,
                      controller_state, controller_state_version, controller_state_outcome,
                      service_vpc_interfaces, created, updated, deleted";

    let service = match sqlx::query_as::<_, ExtensionService>(service_query)
        .bind(service_id)
        .bind(service_type.to_string())
        .bind(deployment_type)
        .bind(service_name)
        .bind(description.unwrap_or(""))
        .bind(tenant_organization_id)
        .bind(initial_version_ctr)
        .bind(sqlx::types::Json(initial_controller_state))
        .bind(initial_controller_state_version)
        .bind(dpu_target)
        .bind(sqlx::types::Json(service_vpc_interfaces))
        .fetch_one(&mut *txn)
        .await
    {
        Ok(service) => service,
        Err(sqlx::Error::Database(db_err))
            if db_err.is_unique_violation()
                && matches!(
                    db_err.constraint(),
                    Some("extension_services_tenant_lowername_unique")
                        | Some("extension_services_dpf_helm_chart_pending_name_unique")
                ) =>
        {
            return Err(DatabaseError::AlreadyFoundError {
                kind: "extension_service",
                id: format!("{}:{}", service_type, service_name),
            });
        }
        Err(e) => return Err(DatabaseError::query(service_query, e)),
    };

    // Insert the initial version using the service id
    let service_id = service.id;

    let version_query = format!(
        "INSERT INTO extension_service_versions
            (service_id, version, data, dpf_service_id, observability, has_credential)
            VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING {}",
        ExtensionServiceVersionInfo::db_table_columns(),
    );

    let version = sqlx::query_as::<_, ExtensionServiceVersionInfo>(sqlx::AssertSqlSafe(
        version_query.as_str(),
    ))
    .bind(service_id)
    .bind(version)
    .bind(data)
    .bind(dpf_service_id)
    .bind(observability.map(sqlx::types::Json))
    .bind(has_credential)
    .fetch_one(&mut *txn)
    .await
    .map_err(|e| DatabaseError::query(&version_query, e))?;

    // Kubernetes Pod services do not participate in this controller.  DPF
    // Helm services do, so record their initial Creating state in the same
    // transaction as the desired V1 data. A committed controller can never
    // observe a DPF service without its initial state-history record.
    if matches!(service_type, ExtensionServiceType::DpfHelmChart) {
        crate::state_history::persist(
            txn,
            crate::state_history::StateHistoryTableId::ExtensionService,
            &service_id,
            &initial_controller_state,
            initial_controller_state_version,
        )
        .await?;
    }

    Ok((service, version))
}

/// Updates an extension service by creating a new version.
/// - Always bumps `updated = now()` on the parent service and optionally updates metadata
///   (name/description)
/// - Inserts a new version with the next version number (1 + current latest version)
/// - Sets `has_credential` on the new version as provided
///
/// If the version check rejects the update, a locking read in `txn` determines
/// the error: an active service returns `ConcurrentModificationError` with the
/// caller's expected version counter; a missing or soft-deleted service returns
/// `NotFoundError`. Neither rejection creates a version.
///
/// # Parameters
/// * `txn`                    - A reference to an active DB transaction
/// * `service_id`             - The id of the extension service to insert new version for
/// * `service_name`           - Optional new name of the extension service, must be unique within the tenant organization
/// * `description`            - Optional new description of the extension service
/// * `service_vpc_interfaces` - Complete service-facing interface requirements
/// * `data`                   - Data of the new version of the extension service
/// * `observability`          - Observability config for the extension service
/// * `has_credential`         - Whether the new extension service version has a credential stored
///   in vault
#[allow(clippy::too_many_arguments)]
pub async fn update(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    service_name: Option<&str>,
    description: Option<&str>,
    service_vpc_interfaces: &[ServiceVpcInterfaceRequirement],
    data: &str,
    observability: Option<ExtensionServiceObservability>,
    has_credential: bool,
    config_version_change: ConfigVersionChange,
) -> Result<(ExtensionService, ExtensionServiceVersionInfo), DatabaseError> {
    // Update the "updated" timestamp of the extension service, and optionally update any provided
    // metadata (name, description)
    let mut builder =
        sqlx::QueryBuilder::new("UPDATE extension_services SET updated = CURRENT_TIMESTAMP");

    if let Some(name) = service_name {
        builder.push(", name = ");
        builder.push_bind(name);
    }
    if let Some(desc) = description {
        builder.push(", description = ");
        builder.push_bind(desc);
    }
    builder.push(", service_vpc_interfaces = ");
    builder.push_bind(sqlx::types::Json(service_vpc_interfaces));
    builder
        .push(", version_ctr = ")
        .push_bind(config_version_change.new.version_nr().cast_signed());
    builder.push(" WHERE id = ");
    builder.push_bind(service_id);
    builder
        .push(" AND version_ctr = ")
        .push_bind(config_version_change.current.version_nr().cast_signed());
    builder.push(" AND deleted IS NULL");
    builder.push(" RETURNING id, type, deployment_type, dpu_target, name, description, tenant_organization_id, version_ctr, controller_state, controller_state_version, controller_state_outcome, service_vpc_interfaces, created, updated, deleted");

    let updated_service = match builder
        .build_query_as::<ExtensionService>()
        .fetch_one(&mut *txn)
        .await
    {
        Ok(service) => service,
        Err(sqlx::Error::RowNotFound) => {
            if !find_by_ids_for_update(txn, &[service_id], false)
                .await?
                .is_empty()
            {
                return Err(DatabaseError::ConcurrentModificationError(
                    "ExtensionService",
                    config_version_change.current.version_nr().to_string(),
                ));
            }
            return Err(DatabaseError::NotFoundError {
                kind: "extension_service",
                id: service_id.to_string(),
            });
        }
        Err(sqlx::Error::Database(db_err))
            if db_err.is_unique_violation()
                && matches!(
                    db_err.constraint(),
                    Some("extension_services_tenant_lowername_unique")
                        | Some("extension_services_dpf_helm_chart_pending_name_unique")
                )
                && service_name.is_some() =>
        {
            return Err(DatabaseError::AlreadyFoundError {
                kind: "extension_service",
                id: format!("conflict on name {}", service_name.unwrap()),
            });
        }
        Err(e) => return Err(DatabaseError::query(builder.sql(), e)),
    };

    // Insert the new version with the next version number.
    // Since all updates will first take the extension service row for update, we do not need to worry
    // about concurrent update issue here.
    let version_query = format!(
        "INSERT INTO extension_service_versions (service_id, version, data, observability, has_credential)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING {}",
        ExtensionServiceVersionInfo::db_table_columns(),
    );

    let new_version = sqlx::query_as::<_, ExtensionServiceVersionInfo>(sqlx::AssertSqlSafe(
        version_query.as_str(),
    ))
    .bind(service_id)
    .bind(config_version_change.new)
    .bind(data)
    .bind(observability.map(sqlx::types::Json))
    .bind(has_credential)
    .fetch_one(&mut *txn)
    .await
    .map_err(|e| DatabaseError::query(&version_query, e))?;

    Ok((updated_service, new_version))
}

pub async fn update_metadata(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    service_name: Option<&str>,
    description: Option<&str>,
) -> Result<ExtensionService, DatabaseError> {
    // Update the "updated" timestamp of the extension service, and optionally update any provided
    // metadata (name, description)
    let mut builder =
        sqlx::QueryBuilder::new("UPDATE extension_services SET updated = CURRENT_TIMESTAMP");

    if let Some(name) = service_name {
        builder.push(", name = ");
        builder.push_bind(name);
    }
    if let Some(desc) = description {
        builder.push(", description = ");
        builder.push_bind(desc);
    }
    builder.push(" WHERE id = ");
    builder.push_bind(service_id);
    builder.push(" AND deleted IS NULL");
    builder.push(" RETURNING id, type, deployment_type, dpu_target, name, description, tenant_organization_id, version_ctr, controller_state, controller_state_version, controller_state_outcome, service_vpc_interfaces, created, updated, deleted");

    let updated_service = match builder
        .build_query_as::<ExtensionService>()
        .fetch_one(&mut *txn)
        .await
    {
        Ok(service) => service,
        Err(sqlx::Error::RowNotFound) => {
            return Err(DatabaseError::NotFoundError {
                kind: "extension_service",
                id: service_id.to_string(),
            });
        }
        Err(sqlx::Error::Database(db_err))
            if db_err.is_unique_violation()
                && matches!(
                    db_err.constraint(),
                    Some("extension_services_tenant_lowername_unique")
                        | Some("extension_services_dpf_helm_chart_pending_name_unique")
                )
                && service_name.is_some() =>
        {
            return Err(DatabaseError::AlreadyFoundError {
                kind: "extension_service",
                id: format!("conflict on name {}", service_name.unwrap()),
            });
        }
        Err(e) => return Err(DatabaseError::query(builder.sql(), e)),
    };

    Ok(updated_service)
}

/// Atomically replaces the stable V1 desired definition of a Ready DPF Helm
/// chart service and requests asynchronous reconciliation of that replacement.
///
/// A DPF Helm chart extension service has exactly one
/// version, V1, for its lifetime. Unlike Kubernetes Pod updates, this replaces
/// V1 in place and never creates V2; all instance attachments continue to
/// reference V1 while the DPUService is patched in place by the controller.
#[allow(clippy::too_many_arguments)]
pub async fn update_dpf_helm_chart_in_place(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    service_name: Option<&str>,
    description: Option<&str>,
    service_vpc_interfaces: &[ServiceVpcInterfaceRequirement],
    normalized_data: &str,
    dpf_service_id: &str,
    stable_version: ConfigVersion,
    expected_version_ctr: i32,
    controller_state_version_change: ConfigVersionChange,
) -> Result<(ExtensionService, ExtensionServiceVersionInfo), DatabaseError> {
    let ConfigVersionChange {
        current: expected_controller_state_version,
        new: next_controller_state_version,
    } = controller_state_version_change;
    let mut builder = sqlx::QueryBuilder::new(
        "UPDATE extension_services SET updated = CURRENT_TIMESTAMP, version_ctr = version_ctr + 1, ",
    );
    builder.push("controller_state = ");
    builder.push_bind(sqlx::types::Json(ExtensionServiceLifecycleState::Updating));
    builder.push(", controller_state_version = ");
    builder.push_bind(next_controller_state_version);
    if let Some(name) = service_name {
        builder.push(", name = ");
        builder.push_bind(name);
    }
    if let Some(desc) = description {
        builder.push(", description = ");
        builder.push_bind(desc);
    }
    builder.push(", service_vpc_interfaces = ");
    builder.push_bind(sqlx::types::Json(service_vpc_interfaces));
    builder.push(" WHERE id = ");
    builder.push_bind(service_id);
    builder.push(" AND type = ");
    builder.push_bind(ExtensionServiceType::DpfHelmChart.to_string());
    builder.push(" AND deleted IS NULL AND version_ctr = ");
    builder.push_bind(expected_version_ctr);
    builder.push(" AND controller_state_version = ");
    builder.push_bind(expected_controller_state_version);
    builder.push(" AND controller_state = ");
    builder.push_bind(sqlx::types::Json(ExtensionServiceLifecycleState::Ready));
    builder.push(
        " RETURNING id, type, deployment_type, dpu_target, name, description, tenant_organization_id, version_ctr, \
          controller_state, controller_state_version, controller_state_outcome, service_vpc_interfaces, created, updated, deleted",
    );

    let updated_service = match builder
        .build_query_as::<ExtensionService>()
        .fetch_one(&mut *txn)
        .await
    {
        Ok(service) => service,
        Err(sqlx::Error::RowNotFound) => {
            return Err(DatabaseError::NotFoundError {
                kind: "active_dpf_helm_chart_extension_service",
                id: service_id.to_string(),
            });
        }
        Err(sqlx::Error::Database(db_err))
            if db_err.is_unique_violation()
                && matches!(
                    db_err.constraint(),
                    Some("extension_services_tenant_lowername_unique")
                        | Some("extension_services_dpf_helm_chart_pending_name_unique")
                )
                && service_name.is_some() =>
        {
            return Err(DatabaseError::AlreadyFoundError {
                kind: "extension_service",
                id: format!("conflict on name {}", service_name.unwrap()),
            });
        }
        Err(error) => return Err(DatabaseError::query(builder.sql(), error)),
    };

    let version_query = format!(
        "UPDATE extension_service_versions
         SET data = $1, dpf_service_id = $2
         WHERE service_id = $3 AND version = $4 AND deleted IS NULL
         RETURNING {}",
        ExtensionServiceVersionInfo::db_table_columns(),
    );
    let version = sqlx::query_as::<_, ExtensionServiceVersionInfo>(sqlx::AssertSqlSafe(
        version_query.as_str(),
    ))
    .bind(normalized_data)
    .bind(dpf_service_id)
    .bind(service_id)
    .bind(stable_version)
    .fetch_one(&mut *txn)
    .await
    .map_err(|error| DatabaseError::query(&version_query, error))?;

    crate::state_history::persist(
        txn,
        crate::state_history::StateHistoryTableId::ExtensionService,
        &service_id,
        &ExtensionServiceLifecycleState::Updating,
        next_controller_state_version,
    )
    .await?;

    Ok((updated_service, version))
}

/// Atomically records the deletion intent for a DPF Helm chart extension
/// service. The DPUService itself is deliberately not touched here: the state
/// controller performs that external operation only after this transaction has
/// committed.
pub async fn request_dpf_helm_chart_deletion(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    stable_version: ConfigVersion,
    expected_state: &ExtensionServiceLifecycleState,
    expected_state_version: ConfigVersion,
) -> DatabaseResult<()> {
    let next_state_version = expected_state_version.increment();
    let service_query = "UPDATE extension_services
                         SET deleted = CURRENT_TIMESTAMP,
                             updated = CURRENT_TIMESTAMP,
                             controller_state = $1::jsonb,
                             controller_state_version = $2
                         WHERE id = $3
                           AND type = $4
                           AND deleted IS NULL
                           AND controller_state = $5::jsonb
                           AND controller_state_version = $6
                         RETURNING id";
    let deleted_service = sqlx::query_scalar::<_, ExtensionServiceId>(service_query)
        .bind(sqlx::types::Json(ExtensionServiceLifecycleState::Deleting))
        .bind(next_state_version)
        .bind(service_id)
        .bind(ExtensionServiceType::DpfHelmChart.to_string())
        .bind(sqlx::types::Json(expected_state))
        .bind(expected_state_version)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(service_query, error))?;
    if deleted_service.is_none() {
        return Err(DatabaseError::NotFoundError {
            kind: "deletable_dpf_helm_chart_extension_service",
            id: service_id.to_string(),
        });
    }

    let version_query = "UPDATE extension_service_versions
                         SET deleted = CURRENT_TIMESTAMP
                         WHERE service_id = $1 AND version = $2 AND deleted IS NULL
                         RETURNING version";
    let deleted_version = sqlx::query_scalar::<_, ConfigVersion>(version_query)
        .bind(service_id)
        .bind(stable_version)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(version_query, error))?;
    if deleted_version.is_none() {
        return Err(DatabaseError::NotFoundError {
            kind: "active_dpf_helm_chart_extension_service_version",
            id: format!("{service_id}/{stable_version}"),
        });
    }

    crate::state_history::persist(
        txn,
        crate::state_history::StateHistoryTableId::ExtensionService,
        &service_id,
        &ExtensionServiceLifecycleState::Deleting,
        next_state_version,
    )
    .await?;

    Ok(())
}

/// `try_update_controller_state` writes the lifecycle state and `new_version`
/// when the version matches `expected_version`.
///
/// A missing service or changed version returns
/// `NotApplied(ControllerStateNotCurrent)` and must not be followed by a history
/// write. `Applied(())` leaves the write in the caller's transaction; database
/// failures remain errors.
pub async fn try_update_controller_state(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    expected_version: ConfigVersion,
    new_version: ConfigVersion,
    new_state: &ExtensionServiceLifecycleState,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let query = "UPDATE extension_services
                 SET controller_state_version = $1, controller_state = $2::jsonb
                 WHERE id = $3
                   AND controller_state_version = $4
                 RETURNING id";
    let updated = sqlx::query_scalar::<_, ExtensionServiceId>(query)
        .bind(new_version)
        .bind(sqlx::types::Json(new_state))
        .bind(service_id)
        .bind(expected_version)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(match updated {
        Some(_) => ConditionalWrite::Applied(()),
        None => ConditionalWrite::NotApplied(ControllerStateNotCurrent),
    })
}

/// Stores the most recent safe controller diagnostic without changing desired
/// lifecycle state or its optimistic-concurrency version.
pub async fn update_controller_state_outcome(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    outcome: PersistentStateHandlerOutcome,
) -> DatabaseResult<()> {
    let query = "UPDATE extension_services
                 SET controller_state_outcome = $1::jsonb
                 WHERE id = $2";
    sqlx::query(query)
        .bind(sqlx::types::Json(outcome))
        .bind(service_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Finds the IDs of extension services, optionally filtered by type, name, and tenant organization ID.
///
/// # Parameters
/// * `service_type` - Optional filter on the type of the extension service
/// * `service_name` - Optional filter by case-insensitive exact match on service name
/// * `tenant_organization_id` - Optional filter by tenant organization ID
/// * `include_deleted` - Whether terminal soft-deleted services should also be included.
///   In-progress deletion remains visible regardless of this flag.
///
/// # Returns
/// A vector of matching `ExtensionServiceId`s (may be empty).
pub async fn find_ids(
    db: impl DbReader<'_>,
    service_type: Option<ExtensionServiceType>,
    service_name: Option<&str>,
    tenant_organization_id: Option<&TenantOrganizationId>,
    include_deleted: bool,
) -> Result<Vec<ExtensionServiceId>, DatabaseError> {
    let mut builder = sqlx::QueryBuilder::new("SELECT id FROM extension_services WHERE true");

    if !include_deleted {
        // A service is soft-deleted before the controller finishes cleanup.
        // Keep it in the ID list until cleanup completes, matching snapshots so
        // inventory does not remove it from REST too early.
        builder.push(" AND (deleted IS NULL OR controller_state ->> 'state' <> 'deleted')");
    }

    if let Some(service_type) = service_type {
        builder.push(" AND type = ");
        builder.push_bind(service_type.to_string());
    }

    if let Some(name) = service_name {
        // Extension service name is case-insensitive
        builder
            .push(" AND lower(name) = lower(")
            .push_bind(name)
            .push(")");
    }

    if let Some(tenant_organization_id) = tenant_organization_id {
        builder.push(" AND tenant_organization_id = ");
        builder.push_bind(tenant_organization_id);
    }

    builder.push(" ORDER BY created DESC");

    builder
        .build_query_as()
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))
}

/// Finds extension services by their IDs, optionally including soft-deleted services.
pub async fn find_by_ids(
    db: impl DbReader<'_>,
    ids: &[ExtensionServiceId],
    include_deleted: bool,
) -> DatabaseResult<Vec<ExtensionService>> {
    find_by_ids_inner(db, ids, include_deleted, false).await
}

/// Locks extension services in ID order for the duration of the caller's transaction.
pub async fn find_by_ids_for_update(
    txn: &mut PgConnection,
    ids: &[ExtensionServiceId],
    include_deleted: bool,
) -> DatabaseResult<Vec<ExtensionService>> {
    find_by_ids_inner(txn, ids, include_deleted, true).await
}

async fn find_by_ids_inner(
    db: impl DbReader<'_>,
    ids: &[ExtensionServiceId],
    include_deleted: bool,
    for_update: bool,
) -> DatabaseResult<Vec<ExtensionService>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut builder = sqlx::QueryBuilder::new(
        "SELECT id, type, deployment_type, dpu_target, name, description, tenant_organization_id, version_ctr,
         controller_state, controller_state_version, controller_state_outcome, service_vpc_interfaces, created, updated, deleted FROM
         extension_services WHERE id = ANY(",
    );
    builder.push_bind(ids);
    builder.push(")");

    if !include_deleted {
        builder.push(" AND deleted IS NULL");
    }

    if for_update {
        builder.push(" ORDER BY id ");
        builder.push(" FOR UPDATE");
    }

    builder
        .build_query_as::<ExtensionService>()
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))
}

pub async fn find_snapshots_by_ids(
    conn: impl DbReader<'_>,
    ids: &[ExtensionServiceId],
) -> DatabaseResult<Vec<ExtensionServiceSnapshot>> {
    // We order the active versions using the version number in descending order
    let query = "WITH versions AS (
        SELECT 
            service_id, version, data, observability, has_credential, created,
            (split_part(split_part(version, '-', 1), 'V', 2))::integer AS version_nr
        FROM extension_service_versions
        WHERE deleted IS NULL AND service_id = ANY($1)
    ),
    agg AS (
        SELECT service_id,
            ARRAY_AGG(version ORDER BY version_nr DESC, created DESC) AS active_versions,
            (ARRAY_AGG(version ORDER BY version_nr DESC, created DESC))[1] AS latest_version
        FROM versions
        GROUP BY service_id
    )
    SELECT
        s.id AS service_id,
        s.name AS service_name,
        s.type AS service_type,
        s.deployment_type,
        s.dpu_target,
        s.version_ctr AS version_ctr,
        s.description AS description,
        s.service_vpc_interfaces AS service_vpc_interfaces,
        s.tenant_organization_id AS tenant_organization_id,
        s.created AS created,
        s.updated AS updated,
        s.deleted AS deleted,
        s.controller_state AS controller_state,
        s.controller_state_version AS controller_state_version,
        s.controller_state_outcome AS controller_state_outcome,
        COALESCE(a.active_versions, ARRAY[]::varchar[]) AS active_versions,
        a.latest_version AS latest_version,
        v.data as latest_data,
        v.observability as latest_observability,
        v.has_credential as latest_has_credential,
        v.created as latest_created
    FROM extension_services s
    LEFT JOIN agg a ON a.service_id = s.id
    LEFT JOIN versions v ON v.service_id = s.id AND v.version = a.latest_version
    WHERE s.id = ANY($1)
      AND (
          s.deleted IS NULL
          OR s.controller_state ->> 'state' <> 'deleted'
      )
    ORDER BY s.created DESC";

    sqlx::query_as::<_, ExtensionServiceSnapshot>(query)
        .bind(ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Finds the requested active version, or the latest active version when none is specified.
/// An absent or soft-deleted service returns [`DatabaseError::NotFoundError`] with kind
/// `"extension_service"`; an active service without a matching version returns
/// `"extension_service_version"`. The lookup borrows the caller's handle for each query;
/// it does not start a transaction. Whether both queries see one snapshot depends on
/// the handle and its transaction isolation.
///
/// A caller can look up the latest version with just an [`AsDbReader`] bound:
///
/// ```rust,no_run
/// use carbide_uuid::extension_service::ExtensionServiceId;
/// use db::db_read::AsDbReader;
/// use db::extension_service::find_version_info;
/// use model::extension_service::ExtensionServiceVersionInfo;
///
/// async fn latest_version(
///     db: &mut impl AsDbReader,
///     service_id: ExtensionServiceId,
/// ) -> db::DatabaseResult<ExtensionServiceVersionInfo> {
///     find_version_info(db, service_id, None).await
/// }
/// ```
pub async fn find_version_info<DB: AsDbReader>(
    conn: &mut DB,
    service_id: ExtensionServiceId,
    version: Option<ConfigVersion>,
) -> DatabaseResult<ExtensionServiceVersionInfo> {
    // We check if the extension service exists first to return a precise service not found error
    let service_query = "SELECT id FROM extension_services WHERE id = $1 AND deleted IS NULL";

    match sqlx::query_scalar::<_, uuid::Uuid>(service_query)
        .bind(service_id)
        .fetch_optional(conn.as_db_reader())
        .await
        .map_err(|e| DatabaseError::query(service_query, e))?
    {
        Some(_) => {}
        None => {
            return Err(DatabaseError::NotFoundError {
                kind: "extension_service",
                id: service_id.to_string(),
            });
        }
    }

    find_version_info_of_known_service(conn.as_db_reader(), service_id, version).await
}

/// Finds a specific version of an extension service, or the latest version if not specified,
/// for callers that have already established the service exists and is not deleted (e.g. via a
/// batched [`find_by_ids`] in the same transaction).
///
/// Unlike [`find_version_info`], this skips the service-existence probe and issues a single
/// query, so an unknown service id surfaces as the version-not-found error rather than the
/// service-not-found error.
///
/// # Parameters
/// * `conn`       - The reader used for the version query
/// * `service_id` - The ID of the extension service
/// * `version`    - Optional specific version number to retrieve. If None, returns the latest version
pub async fn find_version_info_of_known_service(
    conn: impl DbReader<'_>,
    service_id: ExtensionServiceId,
    version: Option<ConfigVersion>,
) -> DatabaseResult<ExtensionServiceVersionInfo> {
    // Build the version lookup query.
    let mut builder = sqlx::QueryBuilder::new(format!(
        "SELECT {} \
         FROM extension_service_versions \
         WHERE deleted IS NULL AND service_id = ",
        ExtensionServiceVersionInfo::db_table_columns(),
    ));
    builder.push_bind(service_id);

    if let Some(v) = version {
        builder.push(" AND version = ");
        builder.push_bind(v);
    } else {
        builder.push(
            " ORDER BY (split_part(split_part(version, '-', 1), 'V', 2))::integer DESC LIMIT 1",
        );
    }

    let query = builder.build_query_as::<ExtensionServiceVersionInfo>();
    match query.fetch_one(conn).await {
        Ok(ver) => Ok(ver),
        Err(sqlx::Error::RowNotFound) => {
            let id_text = if let Some(v) = version {
                format!("{}/{}", service_id, v)
            } else {
                format!("{}/{}", service_id, "latest")
            };
            Err(DatabaseError::NotFoundError {
                kind: "extension_service_version",
                id: id_text,
            })
        }
        Err(e) => Err(DatabaseError::query(builder.sql(), e)),
    }
}

/// Reads the soft-deleted V1 so deletion can recover the DPUService namespace on retry.
pub async fn find_deleted_dpf_helm_chart_version(
    db: impl DbReader<'_>,
    service_id: ExtensionServiceId,
) -> DatabaseResult<ExtensionServiceVersionInfo> {
    // The delete request retires V1 in the same transaction as the service row.
    let mut builder = sqlx::QueryBuilder::new(format!(
        "SELECT {} FROM extension_service_versions
         WHERE deleted IS NOT NULL AND split_part(version, '-', 1) = 'V1'
           AND service_id = ",
        ExtensionServiceVersionInfo::db_table_columns(),
    ));
    builder.push_bind(service_id);
    builder
        .build_query_as()
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(builder.sql(), error))
}

/// Finds version infos for a given extension service, optionally filtered by version numbers.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service
/// * `versions`   - Optional slice of version numbers to filter by. If None, returns all version infos.
pub async fn find_versions_info(
    conn: impl DbReader<'_>,
    service_id: &ExtensionServiceId,
    versions: Option<&[ConfigVersion]>,
) -> DatabaseResult<Vec<ExtensionServiceVersionInfo>> {
    // Build the version lookup query.
    let mut builder = sqlx::QueryBuilder::new(format!(
        "SELECT {} \
         FROM extension_service_versions \
         WHERE deleted IS NULL AND service_id = ",
        ExtensionServiceVersionInfo::db_table_columns(),
    ));
    builder.push_bind(service_id);

    if let Some(versions) = versions {
        builder.push(" AND version = ANY(");
        builder.push_bind(
            versions
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<String>>(),
        );
        builder.push(")");
    }
    builder.push(" ORDER BY (split_part(split_part(version, '-', 1), 'V', 2))::integer DESC");

    let query = builder.build_query_as::<ExtensionServiceVersionInfo>();
    match query.fetch_all(conn).await {
        Ok(versions) => Ok(versions),
        Err(e) => Err(DatabaseError::query(builder.sql(), e)),
    }
}

/// Finds all non-deleted version numbers for a given extension service.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service
pub async fn find_all_versions(
    txn: impl DbReader<'_>,
    service_id: ExtensionServiceId,
) -> DatabaseResult<Vec<ConfigVersion>> {
    let query = "SELECT version FROM extension_service_versions WHERE deleted IS NULL AND service_id = $1 ORDER BY (split_part(split_part(version, '-', 1), 'V', 2))::integer DESC";

    sqlx::query_scalar::<_, ConfigVersion>(query)
        .bind(service_id)
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Finds all active versions for a given list of extension service IDs, optionally locked the
/// services for update.
///
/// This is a helper function for checking validity of instance extension service configuration.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_ids` - A list of extension service IDs to query
///
/// # Returns
/// A map of extension service IDs to their active versions
pub async fn find_versions_by_service_ids(
    txn: &mut PgConnection,
    service_ids: &[ExtensionServiceId],
    for_update: bool,
) -> DatabaseResult<HashMap<ExtensionServiceId, Vec<ConfigVersion>>> {
    if service_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let mut builder = sqlx::QueryBuilder::new(
        "SELECT s.id AS service_id, v.version AS version
        FROM extension_services s
        JOIN extension_service_versions v ON s.id = v.service_id
        WHERE s.deleted IS NULL
          AND v.deleted IS NULL
          AND s.id = ANY(",
    );
    builder.push_bind(service_ids);
    builder.push(
        ")
        ORDER BY s.id, (split_part(split_part(v.version, '-', 1), 'V', 2))::integer DESC",
    );
    if for_update {
        builder.push(" FOR UPDATE");
    }

    let versions = builder
        .build_query_as::<(ExtensionServiceId, ConfigVersion)>()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))?;

    let mut service_versions: HashMap<ExtensionServiceId, Vec<ConfigVersion>> = HashMap::new();
    for (id, version) in versions {
        service_versions.entry(id).or_default().push(version);
    }

    Ok(service_versions)
}

/// Soft deletes an extension service and records the terminal `Deleted`
/// lifecycle transition.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service to soft delete
/// * `expected_controller_state_version` - The current lifecycle version used
///   to atomically record the terminal transition
///
/// # Returns
/// * `Some(service_id)` if the service was successfully soft deleted
/// * `None` if the service is already deleted or not found
/// * `Err` if there is a database error other than RowNotFound
pub async fn soft_delete_service(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    expected_controller_state_version: ConfigVersion,
) -> DatabaseResult<Option<ExtensionServiceId>> {
    let next_controller_state_version = expected_controller_state_version.increment();
    let query = "UPDATE extension_services
            SET deleted = NOW(),
                updated = NOW(),
                controller_state = $1::jsonb,
                controller_state_version = $2,
                controller_state_outcome = NULL
            WHERE id = $3
              AND deleted IS NULL
              AND controller_state_version = $4
            RETURNING id";

    match sqlx::query_as::<_, ExtensionServiceId>(query)
        .bind(sqlx::types::Json(ExtensionServiceLifecycleState::Deleted))
        .bind(next_controller_state_version)
        .bind(service_id)
        .bind(expected_controller_state_version)
        .fetch_one(&mut *txn)
        .await
    {
        Ok(service_id) => {
            crate::state_history::persist(
                txn,
                crate::state_history::StateHistoryTableId::ExtensionService,
                &service_id,
                &ExtensionServiceLifecycleState::Deleted,
                next_controller_state_version,
            )
            .await?;
            Ok(Some(service_id))
        }
        Err(sqlx::Error::RowNotFound) => Ok(None),
        Err(e) => Err(DatabaseError::query(query, e)),
    }
}

/// Soft deletes specific versions of an extension service by setting their deleted timestamp.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service
/// * `versions`   - Optional slice of version numbers to soft delete, rf empty, all non-deleted
///   versions will be soft deleted.
///
/// # Returns
/// A vector of version numbers that were successfully soft deleted (excluding ones that were
/// already deleted or missing).
pub async fn soft_delete_versions(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
    versions: &[ConfigVersion],
) -> DatabaseResult<Vec<ConfigVersion>> {
    let mut builder = sqlx::QueryBuilder::new(
        "UPDATE extension_service_versions SET deleted = NOW() WHERE deleted IS NULL",
    );
    builder.push(" AND service_id = ");
    builder.push_bind(service_id);
    if !versions.is_empty() {
        builder.push(" AND version = ANY(");
        builder.push_bind(
            versions
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<String>>(),
        );
        builder.push(")");
    }
    builder.push(" RETURNING version");

    builder
        .build_query_scalar::<ConfigVersion>()
        .fetch_all(txn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))
}

/// Checks if the extension service is in use by any instance.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service
/// * `versions`   - Optional slice of version numbers to check if the service is in use by any instance
/// * `include_deleted_instances` - Whether to treat a soft-deleted instance
///   whose persisted configuration still refers to the service as in use. Such
///   rows are retained while instance cleanup is still in progress.
pub async fn is_service_in_use(
    conn: impl DbReader<'_>,
    service_id: ExtensionServiceId,
    versions: &[ConfigVersion],
    include_deleted_instances: bool,
) -> DatabaseResult<bool> {
    let mut builder = sqlx::QueryBuilder::new(
        "SELECT 1
           FROM instances
          WHERE ",
    );
    if !include_deleted_instances {
        builder.push("deleted IS NULL AND ");
    }
    builder.push(
        "EXISTS (
                 SELECT 1
                   FROM jsonb_array_elements(extension_services_config->'service_configs') AS cfg
                  WHERE cfg->>'service_id' = ",
    );
    builder.push_bind(service_id.to_string());
    builder.push("::text");

    // If filtering by versions, add a version filter
    if !versions.is_empty() {
        builder.push(" AND cfg->>'version' = ANY(");
        builder.push_bind(
            versions
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<String>>(),
        );
        builder.push(")");
    }

    builder.push(") LIMIT 1");

    let exists = builder
        .build_query_scalar::<i32>()
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))?
        .is_some();

    Ok(exists)
}

/// Returns the subset of (active) versions of an extension service that have credentials.
///
/// # Parameters
/// * `txn`        - A reference to an active DB transaction
/// * `service_id` - The ID of the extension service
/// * `versions`   - Optional slice of version numbers to check if the service has credentials
pub async fn find_versions_with_credentials(
    conn: impl DbReader<'_>,
    service_id: ExtensionServiceId,
    versions: &[ConfigVersion],
) -> DatabaseResult<Vec<ConfigVersion>> {
    let mut builder = sqlx::QueryBuilder::new(
        "SELECT version \
           FROM extension_service_versions \
          WHERE service_id = ",
    );
    builder.push_bind(service_id);
    builder.push(" AND deleted IS NULL AND has_credential = TRUE");

    if !versions.is_empty() {
        builder.push(" AND version = ANY(");
        builder.push_bind(
            versions
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<String>>(),
        );
        builder.push(")");
    }
    builder.push(" ORDER BY (split_part(split_part(version, '-', 1), 'V', 2))::integer DESC");

    builder
        .build_query_scalar::<ConfigVersion>()
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(builder.sql(), e))
}

/// Set the extension service's updated timestamp.
pub async fn set_updated_timestamp(
    txn: &mut PgConnection,
    service_id: ExtensionServiceId,
) -> DatabaseResult<()> {
    let query = "UPDATE extension_services SET updated = NOW() \
             WHERE id = $1 AND deleted IS NULL";
    sqlx::query(query)
        .bind(service_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Reserves an explicit DPF service ID until the caller's transaction ends so
/// concurrent creates cannot claim case variants of the same identity.
/// The caller must use an active READ COMMITTED transaction for the check and write.
async fn ensure_dpf_service_id_unique(
    txn: &mut PgConnection,
    dpf_service_id: &str,
) -> Result<(), DatabaseError> {
    // Lock the dpf_service_id so concurrent creates cannot both
    // claim the same dpf_service_id. This avoids the case where two concurrent
    // create requests both check the same dpf_service_id, find no existing
    // record, then insert at the same time.
    let lock_query = "SELECT pg_advisory_xact_lock(hashtextextended('extension_services:dpf_service_id:' || lower($1), 0))";
    sqlx::query(lock_query)
        .bind(dpf_service_id)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(lock_query, error))?;

    let lookup_query = r#"SELECT 1
        FROM extension_services AS service
        JOIN extension_service_versions AS version ON version.service_id = service.id
        WHERE (service.deleted IS NULL
               OR service.controller_state->>'state' <> 'deleted')
          AND service.type = 'dpf_helm_chart'
          AND lower(version.dpf_service_id) = lower($1)
        LIMIT 1"#;

    let found = sqlx::query_scalar::<_, i32>(lookup_query)
        .bind(dpf_service_id)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(lookup_query, error))?
        .is_some();
    if found {
        return Err(DatabaseError::AlreadyFoundError {
            kind: "dpf_service_id",
            id: dpf_service_id.to_string(),
        });
    }

    Ok(())
}

#[cfg(test)]
mod test_batched_lookups {
    use carbide_test_support::query_counter::count_queries;
    use config_version::ConfigVersion;
    use mac_address::MacAddress;
    use model::controller_outcome::PersistentStateHandlerOutcome;
    use model::extension_service::{
        DpuTarget, ExtensionServiceInterfaceMac, ExtensionServiceLifecycleState,
        ExtensionServiceObservabilityConfig, ExtensionServiceObservabilityConfigType,
        ExtensionServiceObservabilityConfigTypeLogging, ExtensionServiceType,
        ServiceVpcInterfaceRequirement,
    };
    use model::metadata::Metadata;
    use model::tenant::TenantOrganizationId;

    use super::*;
    use crate::TransactionVending as _;

    const TENANT_ORG: &str = "test-org";
    const SQL_VIOLATION_INTERFACE_MAC_ORDINAL_NEGATIVE: &str =
        "extension_service_interface_macs_interface_ordinal_nonnegative";

    #[crate::sqlx_test]
    async fn name_length_migration_preserves_rows(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let [(existing_id, _)] = seed_services(&pool, 1).await.try_into().unwrap();
        // The harness applies all migrations; restore the populated predecessor.
        sqlx::raw_sql(
            "ALTER TABLE extension_services ALTER COLUMN name TYPE VARCHAR(64);
             UPDATE extension_services SET name = repeat('a', 64);",
        )
        .execute(&pool)
        .await?;
        let snapshot = "SELECT to_jsonb(extension_services) FROM extension_services ORDER BY id";
        let before: Vec<serde_json::Value> = sqlx::query_scalar(snapshot).fetch_all(&pool).await?;

        sqlx::raw_sql(include_str!(
            "../migrations/20261130213915_extension_service_name_length.sql"
        ))
        .execute(&pool)
        .await?;
        let after: Vec<serde_json::Value> = sqlx::query_scalar(snapshot).fetch_all(&pool).await?;
        assert_eq!(after, before);

        let mut txn = pool.txn_begin().await?;
        let service_id = ExtensionServiceId::new();
        let version = ConfigVersion::initial();
        let tenant: TenantOrganizationId = TENANT_ORG.parse()?;
        create(
            &mut txn,
            version,
            &service_id,
            &ExtensionServiceType::KubernetesPod,
            ExtensionServiceDeploymentType::DemandDriven,
            None,
            &"b".repeat(65),
            &tenant,
            Some("long-name service"),
            &[],
            "some-data",
            None,
            None,
            false,
        )
        .await?;
        txn.commit().await?;
        let stored = find_by_ids(&pool, &[service_id], false).await?;
        assert_eq!(stored[0].name, "b".repeat(65));

        let mut txn = pool.txn_begin().await?;
        update(
            &mut txn,
            service_id,
            Some(&"c".repeat(256)),
            None,
            &[],
            "updated-data",
            None,
            false,
            version.incremental_change(),
        )
        .await?;
        txn.commit().await?;
        let stored = find_by_ids(&pool, &[service_id, existing_id], false).await?;
        assert_eq!(stored.len(), 2);
        let names: HashMap<_, _> = stored
            .iter()
            .map(|service| (service.id, &service.name))
            .collect();
        assert_eq!(names[&service_id], &"c".repeat(256));
        assert_eq!(names[&existing_id], &"a".repeat(64));

        let error = sqlx::query("UPDATE extension_services SET name = $1 WHERE id = $2")
            .bind("d".repeat(257))
            .bind(service_id)
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("22001")
        );
        let stored = find_by_ids(&pool, &[service_id], false).await?;
        assert_eq!(stored[0].name, "c".repeat(256));
        Ok(())
    }

    /// Verifies existing registrations retain attachment-based placement while the
    /// shipped migration permits selector-free baseline Helm services, so upgrades
    /// preserve old intent and reject inconsistent placement at the database boundary.
    #[crate::sqlx_test]
    async fn deployment_type_migration_preserves_existing_placement(pool: sqlx::PgPool) {
        // Seed both service types, including a deleted Helm registration that must retain policy.
        let [(pod_id, _), (helm_id, _)] = seed_services(&pool, 2).await.try_into().unwrap();
        let mut txn = pool
            .txn_begin()
            .await
            .expect("begin migration contract test");
        sqlx::query(
            "UPDATE extension_services SET type = 'dpf_helm_chart', dpu_target = 'primary',
             deleted = NOW() WHERE id = $1",
        )
        .bind(helm_id)
        .execute(txn.as_mut())
        .await
        .expect("seed historical Helm registration");

        // Restore the predecessor schema so the migration exercises an upgrade with existing data.
        sqlx::raw_sql(
            "ALTER TABLE extension_services DROP COLUMN deployment_type;
             ALTER TABLE extension_services ADD CONSTRAINT extension_services_dpu_target_check CHECK (
                (type = 'dpf_helm_chart' AND dpu_target IS NOT NULL
                    AND dpu_target IN ('primary', 'all_active', 'all'))
                OR (type = 'kubernetes_pod' AND dpu_target IS NULL)
             );",
        )
        .execute(txn.as_mut())
        .await
        .expect("restore predecessor placement schema");

        // Apply the shipped SQL directly so this upgrade proof cannot drift from the migration.
        sqlx::raw_sql(include_str!(
            "../migrations/20261007233104_extension_service_deployment_type.sql"
        ))
        .execute(txn.as_mut())
        .await
        .expect("apply shipped deployment-type migration");

        // Decode migrated rows through the production reader, including soft-deleted services.
        let services = find_by_ids(txn.as_mut(), &[pod_id, helm_id], true)
            .await
            .expect("read migrated registrations");
        assert_eq!(services.len(), 2);
        for service in services {
            assert_eq!(
                service.deployment_type,
                ExtensionServiceDeploymentType::DemandDriven
            );
            assert_eq!(
                service.dpu_target,
                (service.id == helm_id).then_some(DpuTarget::Primary)
            );
        }

        // Baseline must allow no target, but reject placement and unknown policy strings.
        sqlx::query(
            "UPDATE extension_services SET deployment_type = 'baseline', dpu_target = NULL WHERE id = $1",
        )
        .bind(helm_id)
        .execute(txn.as_mut())
        .await
        .expect("baseline Helm registration is valid without a target");
        let cases = [
            // A host-scoped target would contradict baseline's independent placement.
            ("baseline", Some("all")),
            // A required target cannot be removed from an attachment-based Helm service.
            ("demand_driven", None),
            // Unknown policies must not bypass the combined placement constraint.
            ("unknown", None),
        ];
        for (deployment_type, target) in cases {
            let mut attempt = crate::Transaction::begin_inner(&mut txn)
                .await
                .expect("begin invalid-policy savepoint");
            let error = sqlx::query(
                "UPDATE extension_services SET deployment_type = $1, dpu_target = $2 WHERE id = $3",
            )
            .bind(deployment_type)
            .bind(target)
            .bind(helm_id)
            .execute(attempt.as_mut())
            .await
            .expect_err("inconsistent placement must be rejected");
            assert_eq!(
                error
                    .as_database_error()
                    .and_then(|error| error.constraint()),
                Some("extension_services_dpu_target_check"),
            );
            attempt.rollback().await.expect("rollback rejected policy");
        }
        txn.rollback()
            .await
            .expect("discard predecessor-schema test");
    }

    /// Verifies the migration preserves predecessor registrations as unnetworked
    /// and the MAC registry contains and distinguishes identity conflicts, so
    /// later assignment can safely reuse or retry in the same transaction.
    #[crate::sqlx_test]
    async fn service_vpc_migration_and_mac_accessor_contract(pool: sqlx::PgPool) {
        let [(service_id, _), (other_service_id, _)] =
            seed_services(&pool, 2).await.try_into().unwrap();
        let mut txn = pool
            .txn_begin()
            .await
            .expect("begin migration contract test");

        // Restore the actual predecessor schema around a realistic service row, then
        // apply exactly what ships under the migration runner's transaction boundary.
        sqlx::query("DROP TABLE extension_service_interface_macs")
            .execute(txn.as_mut())
            .await
            .expect("remove migrated interface MAC registry");
        sqlx::query("ALTER TABLE extension_services DROP COLUMN service_vpc_interfaces")
            .execute(txn.as_mut())
            .await
            .expect("remove migrated service VPC requirements");
        sqlx::raw_sql(include_str!(
            "../migrations/20260915114932_service_vpc_contracts.sql"
        ))
        .execute(txn.as_mut())
        .await
        .expect("apply shipped service-VPC migration");

        // Existing services must get an empty requirement list, not a missing value
        // that different readers could interpret inconsistently.
        let requirements =
            sqlx::query_scalar::<_, sqlx::types::Json<Vec<ServiceVpcInterfaceRequirement>>>(
                "SELECT service_vpc_interfaces FROM extension_services WHERE id = $1",
            )
            .bind(service_id)
            .fetch_one(txn.as_mut())
            .await
            .expect("read migrated requirement default");
        assert!(requirements.0.is_empty());

        // The database rejects negative ordinals even when a caller bypasses
        // the typed accessor, preserving the zero-based interface contract.
        let mut attempt = crate::Transaction::begin_inner(&mut txn)
            .await
            .expect("begin negative-ordinal savepoint");
        let error = sqlx::query(
            "INSERT INTO extension_service_interface_macs
             (service_id, interface_ordinal, mac_address)
             VALUES ($1, -1, $2)",
        )
        .bind(service_id)
        .bind(MacAddress::new([0x02, 0, 0, 0, 0, 5]))
        .execute(attempt.as_mut())
        .await
        .expect_err("negative interface ordinal must violate the database contract");
        assert_eq!(
            error
                .as_database_error()
                .and_then(|error| error.constraint()),
            Some(SQL_VIOLATION_INTERFACE_MAC_ORDINAL_NEGATIVE)
        );
        attempt
            .rollback()
            .await
            .expect("rollback negative-ordinal savepoint");

        // The accessor rejects ordinals that cannot fit the database column
        // before starting a statement or disturbing the caller's transaction.
        let invalid_ordinal = insert_interface_mac(
            txn.as_mut(),
            ExtensionServiceInterfaceMac {
                service_id,
                interface_ordinal: u32::MAX,
                mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 6]),
            },
        )
        .await
        .expect_err("oversized interface ordinal must fail before insertion");
        assert!(matches!(
            invalid_ordinal,
            InsertExtensionServiceInterfaceMacError::InvalidInterfaceOrdinal(u32::MAX)
        ));

        // Insert ordinals out of order so reads cannot pass by following insertion order.
        let first = ExtensionServiceInterfaceMac {
            service_id,
            interface_ordinal: 0,
            mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 1]),
        };
        let second = ExtensionServiceInterfaceMac {
            service_id,
            interface_ordinal: 1,
            mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 2]),
        };
        insert_interface_mac(txn.as_mut(), second)
            .await
            .expect("insert second ordinal first");
        insert_interface_mac(txn.as_mut(), first)
            .await
            .expect("insert first ordinal second");

        // Reads are deterministic because requirement order defines interface ordinals.
        let assignments = find_interface_macs(txn.as_mut(), service_id)
            .await
            .expect("read assignments");
        assert_eq!(assignments, vec![first, second]);

        // The helper contains each expected constraint failure so registration
        // can inspect it and continue using the surrounding transaction.
        let existing = insert_interface_mac(
            txn.as_mut(),
            ExtensionServiceInterfaceMac {
                mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 4]),
                ..first
            },
        )
        .await
        .expect_err("duplicate ordinal must not overwrite identity");
        assert!(matches!(
            existing,
            InsertExtensionServiceInterfaceMacError::ExistingAssignment { .. }
        ));

        let collision = insert_interface_mac(
            txn.as_mut(),
            ExtensionServiceInterfaceMac {
                service_id: other_service_id,
                interface_ordinal: 0,
                ..first
            },
        )
        .await
        .expect_err("a MAC cannot identify interfaces belonging to different services");
        assert!(matches!(
            collision,
            InsertExtensionServiceInterfaceMacError::MacAddressCollision { .. }
        ));

        // A registry row must never outlive or exist without its owning service.
        let missing_parent = insert_interface_mac(
            txn.as_mut(),
            ExtensionServiceInterfaceMac {
                service_id: ExtensionServiceId::new(),
                interface_ordinal: 0,
                mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 3]),
            },
        )
        .await
        .expect_err("assignment requires its parent service");
        assert!(matches!(
            missing_parent,
            InsertExtensionServiceInterfaceMacError::ServiceNotFound { .. }
        ));

        // The registry must also prevent its existing parent service from being
        // deleted, rather than silently cascading stable identities away.
        sqlx::query("DELETE FROM extension_service_versions WHERE service_id = $1")
            .bind(service_id)
            .execute(txn.as_mut())
            .await
            .expect("remove the predecessor version dependency");
        let mut attempt = crate::Transaction::begin_inner(&mut txn)
            .await
            .expect("begin parent-delete savepoint");
        let error = sqlx::query("DELETE FROM extension_services WHERE id = $1")
            .bind(service_id)
            .execute(attempt.as_mut())
            .await
            .expect_err("service deletion must wait for registry cleanup");
        assert_eq!(
            error
                .as_database_error()
                .and_then(|error| error.constraint()),
            Some(SQL_VIOLATION_INTERFACE_MAC_SERVICE_NOT_FOUND)
        );
        attempt
            .rollback()
            .await
            .expect("rollback parent-delete savepoint");

        // Explicit cleanup returns and removes every identity before parent deletion can proceed.
        let deleted = delete_interface_macs(txn.as_mut(), service_id)
            .await
            .expect("delete assignments");
        assert_eq!(deleted.len(), 2);
        assert!(
            find_interface_macs(txn.as_mut(), service_id)
                .await
                .expect("read deleted assignments")
                .is_empty()
        );
    }

    /// Seed N extension services (each with an initial version), returning their ids and the
    /// exact `ConfigVersion` stored for each so tests can look versions up by exact match.
    async fn seed_services(
        pool: &sqlx::PgPool,
        n: usize,
    ) -> Vec<(ExtensionServiceId, ConfigVersion)> {
        let tenant: TenantOrganizationId = TENANT_ORG.parse().expect("valid tenant org id");
        let mut txn = pool.txn_begin().await.expect("begin");

        // Extension services carry an FK to tenants(organization_id); seed the tenant first.
        crate::tenant::create_and_persist(
            TENANT_ORG.to_string(),
            Metadata {
                name: "Test Org".to_string(),
                description: String::new(),
                labels: std::collections::HashMap::new(),
            },
            None,
            &mut txn,
        )
        .await
        .expect("create tenant");

        let mut seeded = Vec::with_capacity(n);
        for i in 0..n {
            let service_id = ExtensionServiceId::new();
            let version = ConfigVersion::initial();
            create(
                &mut txn,
                version,
                &service_id,
                &ExtensionServiceType::KubernetesPod,
                ExtensionServiceDeploymentType::DemandDriven,
                None,
                &format!("svc-{i}"),
                &tenant,
                Some("test service"),
                &[],
                "some-data",
                None,
                None,
                false,
            )
            .await
            .expect("create extension service");
            seeded.push((service_id, version));
        }
        txn.commit().await.expect("commit");
        seeded
    }

    /// Commits one exclusion change so separate reads can verify durable selector state.
    /// Ordinal zero and slot zero keep these tests focused on membership and version checks.
    async fn commit_chain_exclusion(
        pool: &sqlx::PgPool,
        service_id: ExtensionServiceId,
        dpu_id: DpuMachineId,
        expected_version: Option<ConfigVersion>,
        change: ServiceVpcChainExclusion,
    ) -> ConditionalWrite<ExtensionServiceChainSelector, ChainSelectorNotCurrent> {
        // Give each writer its own transaction, including concurrent test writers.
        let mut txn = pool.txn_begin().await.expect("begin exclusion update");
        let outcome = try_update_chain_exclusion(
            txn.as_mut(),
            service_id,
            0,
            0,
            dpu_id,
            expected_version,
            change,
        )
        .await
        .expect("update chain exclusion");

        // Finish the write before another connection checks persisted membership.
        txn.commit().await.expect("commit exclusion update");
        outcome
    }

    /// Verifies exclusive selector reads block shared reads before any mutation, while two shared
    /// readers coexist and block exclusion updates until both transactions commit, so concurrent
    /// cleanup validation can protect the selector it checks.
    #[crate::sqlx_test]
    async fn chain_selector_locks_share_readers_and_exclude_writers(pool: sqlx::PgPool) {
        use std::time::Duration;

        use crate::db_read::PgPoolReader;
        use crate::test_support::postgres::wait_for_blocked_query;

        // Seed one existing empty selector so the test exercises row locks rather than creation.
        let [(service_id, _)] = seed_services(&pool, 1)
            .await
            .try_into()
            .expect("one registration");
        let service_ids = [service_id];
        let dpu_id = "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg"
            .parse()
            .expect("valid DPU ID");
        let ConditionalWrite::Applied(initial) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            None,
            ServiceVpcChainExclusion::Allow,
        )
        .await
        else {
            panic!("create the initial empty selector");
        };
        // Hold an exclusive read without updating membership to isolate its initial lock mode.
        let mut exclusive = pool
            .txn_begin()
            .await
            .expect("begin exclusive selector read");
        assert_eq!(
            find_chain_selectors_with_lock(
                exclusive.as_mut(),
                &service_ids,
                ChainSelectorLock::Exclusive
            )
            .await
            .expect("lock selector exclusively"),
            vec![initial.clone()]
        );
        let exclusive_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(exclusive.as_mut())
            .await
            .expect("exclusive backend PID");
        let mut first_reader = pool.txn_begin().await.expect("begin first shared reader");

        // Require the exclusive SELECT itself to block a shared reader before any membership write.
        let (first_read, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                find_chain_selectors_with_lock(
                    first_reader.as_mut(),
                    &service_ids,
                    ChainSelectorLock::Shared
                ),
                async {
                    wait_for_blocked_query(
                        &mut PgPoolReader::from(pool.clone()),
                        exclusive_pid,
                        "FROM extension_service_chain_selectors",
                    )
                    .await;
                    exclusive
                        .commit()
                        .await
                        .expect("release exclusive selector read");
                }
            )
        })
        .await
        .expect("shared reader must wait for the exclusive transaction");
        assert_eq!(
            first_read.expect("first shared selector read"),
            vec![initial.clone()]
        );

        // Keep the first shared transaction open while the second acquires the same selector.
        let mut second_reader = pool.txn_begin().await.expect("begin second shared reader");
        let second_read = tokio::time::timeout(
            Duration::from_secs(5),
            find_chain_selectors_with_lock(
                second_reader.as_mut(),
                &service_ids,
                ChainSelectorLock::Shared,
            ),
        )
        .await
        .expect("shared readers must coexist")
        .expect("second shared selector read");
        assert_eq!(second_read, vec![initial.clone()]);
        let first_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(first_reader.as_mut())
            .await
            .expect("first reader backend PID");
        let second_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(second_reader.as_mut())
            .await
            .expect("second reader backend PID");

        // Observe a real exclusion UPDATE waiting for each reader before releasing its transaction.
        let update = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            Some(initial.version),
            ServiceVpcChainExclusion::Exclude,
        );
        let release_readers = async {
            let mut first_observer = PgPoolReader::from(pool.clone());
            let mut second_observer = PgPoolReader::from(pool.clone());
            // PostgreSQL may report either shared transaction as the first UPDATE blocker.
            let (blocking_reader, remaining_reader, remaining_pid) = tokio::select! {
                _ = wait_for_blocked_query(
                    &mut first_observer, first_pid, "UPDATE extension_service_chain_selectors",
                ) => (first_reader, second_reader, second_pid),
                _ = wait_for_blocked_query(
                    &mut second_observer, second_pid, "UPDATE extension_service_chain_selectors",
                ) => (second_reader, first_reader, first_pid),
            };
            blocking_reader
                .commit()
                .await
                .expect("release first reported reader");
            wait_for_blocked_query(
                &mut first_observer,
                remaining_pid,
                "UPDATE extension_service_chain_selectors",
            )
            .await;
            remaining_reader
                .commit()
                .await
                .expect("release remaining shared reader");
        };
        let (updated, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(update, release_readers)
        })
        .await
        .expect("exclusion update must wait for both readers and then finish");

        // Reload the committed selector so an applied response alone cannot hide a lost update.
        let ConditionalWrite::Applied(updated) = updated else {
            panic!("current exclusion update must apply after both readers commit");
        };
        assert_eq!(updated.excluded_dpu_ids, vec![dpu_id]);
        assert_eq!(
            updated.version.version_nr(),
            initial.version.version_nr() + 1
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("find committed exclusion"),
            vec![updated]
        );
    }

    /// Rejects selector creation while a service row is busy and permits a later retry, preventing
    /// controller Instance locks from completing a cycle with service-first configuration updates.
    #[crate::sqlx_test]
    async fn chain_selector_creation_retries_busy_service_without_waiting(pool: sqlx::PgPool) {
        // Only the service row lock drives contention; the DPU identifies an empty active selector.
        let [(service_id, _)] = seed_services(&pool, 1)
            .await
            .try_into()
            .expect("one registration");
        let dpu_id = "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg"
            .parse()
            .expect("valid DPU ID");
        let mut registration = pool.txn_begin().await.expect("begin service config update");
        sqlx::query("SELECT id FROM extension_services WHERE id = $1 FOR UPDATE")
            .bind(service_id)
            .execute(registration.as_mut())
            .await
            .expect("hold service config lock");

        // Attempt the initial active publication while the independent config writer retains its lock.
        let mut publication = pool
            .txn_begin()
            .await
            .expect("begin active selector publication");
        let rejected = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            try_update_chain_exclusion(
                publication.as_mut(),
                service_id,
                0,
                0,
                dpu_id,
                None,
                ServiceVpcChainExclusion::Allow,
            ),
        )
        .await
        .expect("selector creation must reject a busy service without waiting")
        .expect("service lock contention is a conditional rejection");
        assert_eq!(
            rejected,
            ConditionalWrite::NotApplied(ChainSelectorNotCurrent)
        );
        publication
            .commit()
            .await
            .expect("commit rejected publication");

        // No selector may persist before releasing the service-first writer's lock.
        assert!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("find rejected selector creation")
                .is_empty()
        );
        registration
            .commit()
            .await
            .expect("finish service config update");

        // A fresh retry must create the versioned empty selector after the transient lock clears.
        let ConditionalWrite::Applied(created) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            None,
            ServiceVpcChainExclusion::Allow,
        )
        .await
        else {
            panic!("selector creation must apply after service contention clears");
        };
        assert!(created.excluded_dpu_ids.is_empty());
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("find retried selector creation"),
            vec![created]
        );
    }

    /// Rejects one of two competing exclusion updates and preserves both DPUs after retry,
    /// preventing retirement on one DPU from reopening the chain on another.
    /// Allowing one DPU afterward must preserve the sibling's committed exclusion.
    #[crate::sqlx_test]
    async fn chain_exclusions_preserve_siblings_after_version_conflict(pool: sqlx::PgPool) {
        // The registration supplies the foreign key; the two DPU IDs drive membership.
        let [(service_id, _)] = seed_services(&pool, 1)
            .await
            .try_into()
            .expect("one registration");
        let dpu_ids: [DpuMachineId; 2] = [
            "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg",
            "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng",
        ]
        .map(|id| id.parse().expect("valid DPU ID"));
        // Create a versioned empty selector so both writers compete against the same existing row.
        let ConditionalWrite::Applied(initial) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_ids[0],
            None,
            ServiceVpcChainExclusion::Allow,
        )
        .await
        else {
            panic!("an absent selector must be created");
        };

        // Confirm the empty selector exists before both writers use its version.
        assert!(initial.excluded_dpu_ids.is_empty());
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read initial selector"),
            vec![initial.clone()],
        );

        // Race independent transactions against the same persisted version.
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                commit_chain_exclusion(
                    &pool,
                    service_id,
                    dpu_ids[0],
                    Some(initial.version),
                    ServiceVpcChainExclusion::Exclude,
                ),
                commit_chain_exclusion(
                    &pool,
                    service_id,
                    dpu_ids[1],
                    Some(initial.version),
                    ServiceVpcChainExclusion::Exclude,
                ),
            )
        })
        .await
        .expect("competing exclusion writes must finish");

        // Exactly one writer may consume the version, leaving one exclusion persisted.
        assert_eq!(
            usize::from(matches!(first, ConditionalWrite::Applied(_)))
                + usize::from(matches!(second, ConditionalWrite::Applied(_))),
            1,
        );
        let committed = find_chain_selectors(&pool, service_id)
            .await
            .expect("read winning exclusion")
            .pop()
            .expect("selector remains");
        assert_eq!(committed.excluded_dpu_ids.len(), 1);
        assert_eq!(
            committed.version.version_nr(),
            initial.version.version_nr() + 1
        );
        let pending_dpu = dpu_ids
            .into_iter()
            .find(|id| !committed.excluded_dpu_ids.contains(id))
            .expect("one DPU still needs exclusion");

        // Retry only the rejected DPU against the refreshed version.
        let ConditionalWrite::Applied(retried) = commit_chain_exclusion(
            &pool,
            service_id,
            pending_dpu,
            Some(committed.version),
            ServiceVpcChainExclusion::Exclude,
        )
        .await
        else {
            panic!("retry with the current version must apply");
        };

        // The retry must retain the winning writer's exclusion as well as its own.
        assert_eq!(retried.excluded_dpu_ids.len(), 2);
        assert!(
            dpu_ids
                .iter()
                .all(|id| retried.excluded_dpu_ids.contains(id))
        );
        assert_eq!(
            retried.version.version_nr(),
            committed.version.version_nr() + 1
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read merged exclusions"),
            vec![retried.clone()],
        );

        // Remove only one DPU's exclusion using the version that contains both exclusions.
        let ConditionalWrite::Applied(activation) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_ids[0],
            Some(retried.version),
            ServiceVpcChainExclusion::Allow,
        )
        .await
        else {
            panic!("current activation must remove only its own exclusion");
        };

        // The independent read must retain the sibling and the advanced membership version.
        assert_eq!(activation.excluded_dpu_ids, vec![dpu_ids[1]]);
        assert_eq!(
            activation.version.version_nr(),
            retried.version.version_nr() + 1
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read sibling exclusion after activation"),
            vec![activation],
        );
    }

    /// Retains empty selector versions and rejects stale activation after another retirement,
    /// preventing delayed work from reconnecting a service to a reused slot.
    #[crate::sqlx_test]
    async fn chain_exclusions_reject_stale_activation_and_retain_empty_versions(
        pool: sqlx::PgPool,
    ) {
        // The registration supplies the foreign key; one DPU drives the lifecycle changes.
        let [(service_id, _)] = seed_services(&pool, 1)
            .await
            .try_into()
            .expect("one registration");
        let dpu_id: DpuMachineId = "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg"
            .parse()
            .expect("valid DPU ID");

        // Record the first retirement and check it through a separate database read.
        let ConditionalWrite::Applied(first_retirement) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            None,
            ServiceVpcChainExclusion::Exclude,
        )
        .await
        else {
            panic!("first retirement must create the selector");
        };
        assert_eq!(first_retirement.excluded_dpu_ids, vec![dpu_id]);
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read first retirement"),
            vec![first_retirement.clone()],
        );

        // Repeat the same membership request without creating another desired version.
        assert_eq!(
            commit_chain_exclusion(
                &pool,
                service_id,
                dpu_id,
                Some(first_retirement.version),
                ServiceVpcChainExclusion::Exclude,
            )
            .await,
            ConditionalWrite::Applied(first_retirement.clone()),
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read repeated retirement"),
            vec![first_retirement.clone()],
        );

        // Model the exclusion removal that follows a caller-validated activation.
        let ConditionalWrite::Applied(activation) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            Some(first_retirement.version),
            ServiceVpcChainExclusion::Allow,
        )
        .await
        else {
            panic!("current activation must remove the exclusion");
        };

        // Keep the empty row and its new version so absence cannot reset concurrency checks.
        assert!(activation.excluded_dpu_ids.is_empty());
        assert_eq!(
            activation.version.version_nr(),
            first_retirement.version.version_nr() + 1
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read retained empty selector"),
            vec![activation.clone()],
        );

        // Retire the same DPU again using the version established by activation.
        let ConditionalWrite::Applied(second_retirement) = commit_chain_exclusion(
            &pool,
            service_id,
            dpu_id,
            Some(activation.version),
            ServiceVpcChainExclusion::Exclude,
        )
        .await
        else {
            panic!("second retirement must restore the exclusion");
        };
        assert_eq!(second_retirement.excluded_dpu_ids, vec![dpu_id]);
        assert_eq!(
            second_retirement.version.version_nr(),
            activation.version.version_nr() + 1
        );
        assert_eq!(
            find_chain_selectors(&pool, service_id)
                .await
                .expect("read second retirement"),
            vec![second_retirement.clone()],
        );

        let stale_activations = [
            // A delayed activation cannot consume the earlier retirement's version again.
            ("old activation", Some(first_retirement.version)),
            // A stale absence snapshot cannot replace an existing selector.
            ("old absence observation", None),
        ];
        for (scenario, expected_version) in stale_activations {
            // Attempt the stale removal, then read the retained exclusion independently.
            assert_eq!(
                commit_chain_exclusion(
                    &pool,
                    service_id,
                    dpu_id,
                    expected_version,
                    ServiceVpcChainExclusion::Allow,
                )
                .await,
                ConditionalWrite::NotApplied(ChainSelectorNotCurrent),
                "{scenario}",
            );
            assert_eq!(
                find_chain_selectors(&pool, service_id)
                    .await
                    .expect("read after stale activation"),
                vec![second_retirement.clone()],
                "{scenario}",
            );
        }
    }

    /// Concurrent creates using case variants must serialize on one advisory lock,
    /// so only one active service can own the case-insensitive DPF identity.
    #[crate::sqlx_test]
    async fn concurrent_creates_reserve_case_insensitive_dpf_service_id(pool: sqlx::PgPool) {
        // Seed the shared tenant used by both otherwise-independent create transactions.
        seed_services(&pool, 0).await;
        let tenant: TenantOrganizationId = TENANT_ORG.parse().expect("valid tenant");
        let version = ConfigVersion::initial();
        let first_service_id = ExtensionServiceId::new();
        let claimed_id = "contended-dpf-id";
        let claimed_data = r#"{"serviceID":"contended-dpf-id","values":{"payload":"\u0000"}}"#;
        let mut first = pool.txn_begin().await.expect("begin first create");
        let first_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *first)
            .await
            .expect("get first backend");
        create(
            &mut first,
            version,
            &first_service_id,
            &ExtensionServiceType::DpfHelmChart,
            ExtensionServiceDeploymentType::DemandDriven,
            Some(DpuTarget::AllActive),
            "first-service",
            &tenant,
            None,
            &[],
            claimed_data,
            Some(claimed_id),
            None,
            false,
        )
        .await
        .expect("first create reserves the identity");

        // Start a case-variant create and verify it waits on the normalized
        // lock key.
        let upper_id = "CONTENDED-DPF-ID";
        let upper_data = r#"{"serviceID":"CONTENDED-DPF-ID"}"#;
        let second_service_id = ExtensionServiceId::new();
        let mut second = pool.txn_begin().await.expect("begin second create");
        let second_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *second)
            .await
            .expect("get second backend");
        {
            let create_second = create(
                &mut second,
                version,
                &second_service_id,
                &ExtensionServiceType::DpfHelmChart,
                ExtensionServiceDeploymentType::DemandDriven,
                Some(DpuTarget::AllActive),
                "second-service",
                &tenant,
                None,
                &[],
                upper_data,
                Some(upper_id),
                None,
                false,
            );
            tokio::pin!(create_second);
            let blocked = async {
                loop {
                    let blocked: bool = sqlx::query_scalar(
                        "SELECT $1::integer = ANY(pg_blocking_pids($2::integer))",
                    )
                    .bind(first_pid)
                    .bind(second_pid)
                    .fetch_one(&pool)
                    .await
                    .expect("inspect competing transaction");
                    if blocked {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                result = &mut create_second => panic!("second create completed before first committed: {result:?}"),
                result = tokio::time::timeout(std::time::Duration::from_secs(10), blocked) => {
                    result.expect("case variants must use the same advisory lock");
                }
            }

            // Commit the winner; the waiter must then observe the
            // case-insensitive collision.
            first.commit().await.expect("commit first create");
            let error =
                tokio::time::timeout(std::time::Duration::from_secs(10), &mut create_second)
                    .await
                    .expect("second create resumes after commit")
                    .expect_err("case-variant identity must be rejected");
            assert!(matches!(
                error,
                DatabaseError::AlreadyFoundError { kind: "dpf_service_id", id } if id == upper_id
            ));
        }

        // A rejected transaction must not persist a second owner.
        second
            .commit()
            .await
            .expect("commit rejected create transaction");
        let owners: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM extension_service_versions WHERE lower(dpf_service_id) = lower($1)",
        )
        .bind(claimed_id)
        .fetch_one(&pool)
        .await
        .expect("count persisted owners");
        assert_eq!(owners, 1);
    }

    #[crate::sqlx_test]
    async fn update_rejects_stale_missing_and_deleted_services(pool: sqlx::PgPool) {
        let seeded = seed_services(&pool, 2).await;
        let (active_service_id, initial_version) = seeded[0];
        let (deleted_service_id, _) = seeded[1];
        let missing_service_id = ExtensionServiceId::new();
        let mut txn = pool.txn_begin().await.expect("begin winning updates");
        for (service_id, version) in seeded {
            let (service, _) = update(
                &mut txn,
                service_id,
                Some(&format!("winner-{service_id}")),
                Some("winning description"),
                &[],
                "winning data",
                None,
                false,
                version.incremental_change(),
            )
            .await
            .expect("write a newer configuration");
            if service_id == deleted_service_id {
                assert_eq!(
                    soft_delete_service(
                        &mut txn,
                        service_id,
                        service.status.controller_state.version,
                    )
                    .await
                    .expect("soft delete service"),
                    Some(service_id)
                );
            }
        }
        txn.commit().await.expect("commit winning updates");

        struct Case {
            scenario: &'static str,
            service_id: ExtensionServiceId,
            expected_error: DatabaseError,
        }
        let cases = [
            Case {
                scenario: "active service with a stale counter",
                service_id: active_service_id,
                expected_error: DatabaseError::ConcurrentModificationError(
                    "ExtensionService",
                    "1".to_string(),
                ),
            },
            Case {
                scenario: "missing service",
                service_id: missing_service_id,
                expected_error: DatabaseError::NotFoundError {
                    kind: "extension_service",
                    id: missing_service_id.to_string(),
                },
            },
            Case {
                scenario: "soft-deleted service with a stale counter",
                service_id: deleted_service_id,
                expected_error: DatabaseError::NotFoundError {
                    kind: "extension_service",
                    id: deleted_service_id.to_string(),
                },
            },
        ];
        for Case {
            scenario,
            service_id,
            expected_error,
        } in cases
        {
            let mut txn = pool.txn_begin().await.expect("begin stale update");
            let before = find_by_ids(&mut txn, &[service_id], true)
                .await
                .expect("load parent before rejected update");
            let versions_before = find_versions_info(&mut txn, &service_id, None)
                .await
                .expect("load versions before rejected update");

            let error = update(
                &mut txn,
                service_id,
                Some("stale name"),
                Some("stale description"),
                &[],
                "stale data",
                None,
                true,
                initial_version.incremental_change(),
            )
            .await
            .expect_err(scenario);
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected_error),
                "{scenario}: error variant"
            );
            assert_eq!(
                error.to_string(),
                expected_error.to_string(),
                "{scenario}: error details"
            );
            // Commit to prove rejection didn't leave any database changes.
            txn.commit().await.expect("commit rejected update");

            let after = find_by_ids(&pool, &[service_id], true)
                .await
                .expect("reload parent after rejected update");
            let versions_after = find_versions_info(&pool, &service_id, None)
                .await
                .expect("reload versions after rejected update");
            assert_eq!(after.len(), before.len(), "{scenario}: parent count");
            assert_eq!(
                after.first().map(|service| (
                    &service.name,
                    &service.description,
                    service.version_ctr,
                    service.updated,
                    service.deleted,
                )),
                before.first().map(|service| (
                    &service.name,
                    &service.description,
                    service.version_ctr,
                    service.updated,
                    service.deleted,
                )),
                "{scenario}: parent fields must not change"
            );
            assert_eq!(
                versions_after
                    .iter()
                    .map(|version| (
                        version.version,
                        &version.data,
                        &version.observability,
                        version.has_credential,
                        version.created,
                        version.deleted,
                    ))
                    .collect::<Vec<_>>(),
                versions_before
                    .iter()
                    .map(|version| (
                        version.version,
                        &version.data,
                        &version.observability,
                        version.has_credential,
                        version.created,
                        version.deleted,
                    ))
                    .collect::<Vec<_>>(),
                "{scenario}: version rows must not change"
            );
        }
    }

    #[crate::sqlx_test]
    async fn dpf_helm_chart_controller_persistence_is_versioned_and_retained(pool: sqlx::PgPool) {
        let tenant: TenantOrganizationId = TENANT_ORG.parse().expect("valid tenant org id");
        let service_id = ExtensionServiceId::new();
        let mut txn = pool.txn_begin().await.expect("begin");
        crate::tenant::create_and_persist(
            TENANT_ORG.to_string(),
            Metadata {
                name: "Test Org".to_string(),
                description: String::new(),
                labels: std::collections::HashMap::new(),
            },
            None,
            &mut txn,
        )
        .await
        .expect("create tenant");

        create(
            &mut txn,
            ConfigVersion::initial(),
            &service_id,
            &ExtensionServiceType::DpfHelmChart,
            ExtensionServiceDeploymentType::DemandDriven,
            Some(DpuTarget::AllActive),
            "dpf-service",
            &tenant,
            Some("DPF Helm chart service"),
            &[],
            "{\"chart\": \"example\"}",
            None,
            None,
            false,
        )
        .await
        .expect("create DPF Helm chart service");

        let creating = find_by_ids(&mut txn, &[service_id], false)
            .await
            .map(|mut services| services.pop())
            .expect("load controller record")
            .expect("controller record exists");
        assert_eq!(
            creating.status.controller_state.value,
            ExtensionServiceLifecycleState::Creating
        );
        assert!(creating.status.controller_state_outcome.is_none());
        assert_eq!(creating.status.controller_state.version.version_nr(), 1);

        let initial_history = crate::state_history::for_object(
            &mut txn,
            crate::state_history::StateHistoryTableId::ExtensionService,
            &service_id,
        )
        .await
        .expect("load initial state history");
        assert_eq!(initial_history.len(), 1);
        assert_eq!(
            serde_json::from_str::<ExtensionServiceLifecycleState>(&initial_history[0].state)
                .expect("initial state history is lifecycle JSON"),
            ExtensionServiceLifecycleState::Creating
        );

        let active_version = creating.status.controller_state.version.increment();
        assert_eq!(
            try_update_controller_state(
                &mut txn,
                service_id,
                creating.status.controller_state.version,
                active_version,
                &ExtensionServiceLifecycleState::Ready,
            )
            .await
            .expect("CAS state transition"),
            ConditionalWrite::Applied(())
        );
        crate::state_history::persist(
            &mut txn,
            crate::state_history::StateHistoryTableId::ExtensionService,
            &service_id,
            &ExtensionServiceLifecycleState::Ready,
            active_version,
        )
        .await
        .expect("persist state history");
        assert_eq!(
            try_update_controller_state(
                &mut txn,
                service_id,
                creating.status.controller_state.version,
                active_version.increment(),
                &ExtensionServiceLifecycleState::Failed,
            )
            .await
            .expect("stale CAS is not a database error"),
            ConditionalWrite::NotApplied(ControllerStateNotCurrent)
        );

        let outcome = PersistentStateHandlerOutcome::DoNothing { source_ref: None };
        update_controller_state_outcome(&mut txn, service_id, outcome.clone())
            .await
            .expect("persist controller outcome");
        soft_delete_service(&mut txn, service_id, active_version)
            .await
            .expect("soft delete service");

        assert!(
            find_by_ids(&mut txn, &[service_id], false)
                .await
                .expect("exclude soft-deleted controller record")
                .is_empty(),
            "find_by_ids excludes soft-deleted services unless requested"
        );
        let deleted_record = find_by_ids(&mut txn, &[service_id], true)
            .await
            .map(|mut services| services.pop())
            .expect("load soft-deleted controller record")
            .expect("soft-deleted controller record is retained");
        assert!(deleted_record.deleted.is_some());
        assert_eq!(
            deleted_record.status.controller_state.value,
            ExtensionServiceLifecycleState::Deleted
        );
        assert_eq!(
            deleted_record.status.controller_state.version.version_nr(),
            active_version.version_nr() + 1
        );
        assert_eq!(deleted_record.status.controller_state_outcome, None);

        let deleted_history = crate::state_history::for_object(
            &mut txn,
            crate::state_history::StateHistoryTableId::ExtensionService,
            &service_id,
        )
        .await
        .expect("load deleted state history");
        assert_eq!(deleted_history.len(), 3);
        assert_eq!(
            deleted_history[2].state_version,
            deleted_record.status.controller_state.version
        );

        let ids = find_ids(
            &mut txn,
            Some(ExtensionServiceType::DpfHelmChart),
            None,
            None,
            true,
        )
        .await
        .expect("list DPF controller ids");
        assert_eq!(ids, vec![service_id]);
    }

    #[crate::sqlx_test]
    async fn find_by_ids_collapses_n_plus_one(pool: sqlx::PgPool) {
        const N: usize = 8;
        let seeded = seed_services(&pool, N).await;
        let ids = seeded.iter().map(|(id, _)| *id).collect::<Vec<_>>();

        // Use the pool directly so the counts only include the queries under test.

        // BEFORE: find_by_ids called with a 1-element slice per service (the pattern in dpu.rs).
        let (looped, before_count) = {
            let pool = &pool;
            let ids = &ids;
            count_queries(async move {
                let mut names = std::collections::HashMap::new();
                for id in ids {
                    let service = find_by_ids(pool, &[*id], false)
                        .await
                        .expect("find_by_ids")
                        .into_iter()
                        .next()
                        .expect("service present");
                    names.insert(service.id, service.name);
                }
                names
            })
            .await
        };

        // AFTER: a single find_by_ids over the whole set.
        let (batched, after_count) = {
            let pool = &pool;
            let ids = &ids;
            count_queries(async move { find_by_ids(pool, ids, false).await.expect("find_by_ids") })
                .await
        };

        // Data equality: same set of (id -> name) pairs.
        assert_eq!(batched.len(), N, "batched returned all N services");
        let batched_names = batched
            .into_iter()
            .map(|service| (service.id, service.name))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            looped, batched_names,
            "batched find_by_ids returns the same id->name mapping as the loop"
        );

        // Bite-check: the loop MUST be more than one query.
        assert!(
            before_count > 1,
            "bite-check failed: looped find_by_ids issued {before_count} queries (expected > 1)"
        );
        assert_eq!(
            before_count, N,
            "looped find_by_ids issues one query per id"
        );
        assert_eq!(
            after_count, 1,
            "batched find_by_ids issues a single query for the whole set"
        );

        println!(
            "extension_service by-id N+1: before(loop find_by_ids)={before_count} after(find_by_ids batch)={after_count} (N={N})"
        );
    }

    #[crate::sqlx_test]
    async fn find_version_info_of_known_service_skips_existence_probe(pool: sqlx::PgPool) {
        let seeded = seed_services(&pool, 1).await;
        let (service_id, version) = seeded[0];

        // Use the pool directly so the counts only include the queries under test.

        // find_version_info: existence probe + version lookup.
        let (probed_info, probed_count) = {
            let pool = &pool;
            count_queries(async move {
                find_version_info(
                    &mut crate::db_read::PgPoolReader::from(pool.clone()),
                    service_id,
                    Some(version),
                )
                .await
                .expect("find_version_info")
            })
            .await
        };

        // find_version_info_of_known_service: the version lookup alone.
        let (unprobed_info, unprobed_count) = {
            let pool = &pool;
            count_queries(async move {
                find_version_info_of_known_service(pool, service_id, Some(version))
                    .await
                    .expect("find_version_info_of_known_service")
            })
            .await
        };

        // Data equality: both lookups return the same version row.
        assert_eq!(
            (
                probed_info.service_id,
                probed_info.version,
                probed_info.data,
                probed_info.observability,
                probed_info.has_credential,
                probed_info.created,
            ),
            (
                unprobed_info.service_id,
                unprobed_info.version,
                unprobed_info.data,
                unprobed_info.observability,
                unprobed_info.has_credential,
                unprobed_info.created,
            ),
            "both lookups return the same version info"
        );

        assert_eq!(
            probed_count, 2,
            "find_version_info issues two queries (existence probe + version lookup)"
        );
        assert_eq!(
            unprobed_count, 1,
            "find_version_info_of_known_service issues the version lookup alone"
        );

        println!(
            "extension_service version lookup: find_version_info={probed_count} \
             find_version_info_of_known_service={unprobed_count}"
        );
    }

    /// Inventory enumeration and exact snapshots retain deletion intent until the
    /// controller confirms finalization, while ordinary active services remain visible.
    /// The retired V1 stays readable by cleanup so it can locate the DPUService.
    #[crate::sqlx_test]
    async fn inventory_ids_retain_in_progress_deletion(pool: sqlx::PgPool) {
        let [(active_id, _), (deleting_id, version)] =
            seed_services(&pool, 2).await.try_into().unwrap();
        let mut txn = pool
            .txn_begin()
            .await
            .expect("begin inventory lifecycle test");
        sqlx::query(
            "UPDATE extension_services SET type = 'dpf_helm_chart', dpu_target = 'all_active',
             controller_state = '{\"state\":\"creating\"}'::jsonb WHERE id = $1",
        )
        .bind(deleting_id)
        .execute(&mut *txn)
        .await
        .expect("prepare DPF registration");
        let controller_version = find_by_ids(&mut txn, &[deleting_id], false)
            .await
            .expect("load DPF registration")
            .pop()
            .expect("registration exists")
            .status
            .controller_state
            .version;
        sqlx::query(
            "UPDATE extension_services SET created = '2026-01-01'::timestamptz WHERE id = $1",
        )
        .bind(active_id)
        .execute(&mut *txn)
        .await
        .expect("order active service before DPF registration");

        // Store the Helm definition as text so cleanup can recover the full version after deletion.
        let helm_data = r#"{
            "repoURL":"oci://registry.example.com/charts",
            "chartName":"test-service",
            "chartVersion":"1.0.0",
            "serviceID":"test-service",
            "deployInCluster":false,
            "security":{"privileged":false},
            "namespace":"tenant-workloads",
            "values":{"payload":"\u0000"}
        }"#;
        sqlx::query("UPDATE extension_service_versions SET data = $1 WHERE service_id = $2")
            .bind(helm_data)
            .bind(deleting_id)
            .execute(&mut *txn)
            .await
            .expect("store Helm definition before deletion");
        request_dpf_helm_chart_deletion(
            &mut txn,
            deleting_id,
            version,
            &ExtensionServiceLifecycleState::Creating,
            controller_version,
        )
        .await
        .expect("record deletion intent");

        // Cleanup must recover the retired V1 intact, including escaped NULs in Helm values.
        let retired = find_deleted_dpf_helm_chart_version(txn.as_mut(), deleting_id)
            .await
            .expect("read retired V1");
        assert_eq!(
            retired.data, helm_data,
            "the retired Helm definition is available for namespace recovery"
        );

        for finalized in [false, true] {
            if finalized {
                let deleting_version = find_by_ids(&mut txn, &[deleting_id], true)
                    .await
                    .expect("load deleting registration")
                    .pop()
                    .expect("registration retained")
                    .status
                    .controller_state
                    .version;
                assert_eq!(
                    try_update_controller_state(
                        &mut txn,
                        deleting_id,
                        deleting_version,
                        deleting_version.increment(),
                        &ExtensionServiceLifecycleState::Deleted,
                    )
                    .await
                    .expect("finalize DPF deletion"),
                    ConditionalWrite::Applied(())
                );
            }
            let ids = find_ids(&mut txn, None, None, None, false)
                .await
                .expect("enumerate inventory");
            assert_eq!(
                ids,
                if finalized {
                    vec![active_id]
                } else {
                    vec![deleting_id, active_id]
                }
            );
            let controller_ids = find_ids(&mut txn, None, None, None, true)
                .await
                .expect("enumerate controller records including terminal deletion");
            assert_eq!(controller_ids, vec![deleting_id, active_id]);
            let snapshots = find_snapshots_by_ids(&mut txn, &[active_id, deleting_id])
                .await
                .expect("read exact inventory snapshots");
            assert_eq!(snapshots.len(), ids.len());
            assert!(
                snapshots
                    .iter()
                    .all(|snapshot| ids.contains(&snapshot.service_id))
            );

            // Lifecycle visibility must not bypass type/name/tenant filters.
            let tenant = TENANT_ORG.parse().expect("tenant organization id");
            let filtered = find_ids(
                &mut txn,
                Some(ExtensionServiceType::DpfHelmChart),
                Some("SVC-1"),
                Some(&tenant),
                false,
            )
            .await
            .expect("enumerate filtered inventory");
            assert_eq!(filtered, if finalized { vec![] } else { vec![deleting_id] });
        }
        txn.rollback().await.expect("discard lifecycle test");
    }

    #[crate::sqlx_test]
    async fn snapshot_rejects_malformed_older_active_version(pool: sqlx::PgPool) {
        let [(service_id, initial_version)] = seed_services(&pool, 1).await.try_into().unwrap();
        let mut txn = pool.txn_begin().await.expect("begin snapshot decode test");
        let version_change = initial_version.incremental_change();
        let (_, updated) = update(
            &mut txn,
            service_id,
            None,
            None,
            &[],
            "updated pod definition",
            None,
            false,
            version_change,
        )
        .await
        .expect("create valid latest version");

        let [snapshot] = find_snapshots_by_ids(&mut txn, &[service_id])
            .await
            .expect("read complete active version inventory")
            .try_into()
            .expect("one service snapshot");
        assert_eq!(
            snapshot.active_versions,
            vec![updated.version, initial_version]
        );

        // `ConfigVersion` cannot represent this malformed value. Keep the numeric
        // prefix valid so the snapshot query's integer cast succeeds and the older
        // row is aggregated.
        sqlx::query(
            "UPDATE extension_service_versions SET version = 'V1-Tbad'
             WHERE service_id = $1 AND version = $2",
        )
        .bind(service_id)
        .bind(initial_version)
        .execute(&mut *txn)
        .await
        .expect("corrupt only the older version's timestamp");

        let latest = find_version_info_of_known_service(&mut txn, service_id, None)
            .await
            .expect("the latest version still decodes");
        assert_eq!(latest.version, updated.version);

        let error = find_snapshots_by_ids(&mut txn, &[service_id])
            .await
            .expect_err("a malformed older version must fail the complete snapshot");
        let DatabaseError::Sqlx(annotated) = &error else {
            panic!("expected Sqlx, got {error:?}");
        };
        let sqlx::Error::ColumnDecode { index, source } = &annotated.source else {
            panic!("expected ColumnDecode, got {error:?}");
        };
        assert_eq!(index, "active_versions");
        assert!(
            matches!(
                source.downcast_ref::<config_version::ConfigVersionParseError>(),
                Some(config_version::ConfigVersionParseError::VersionFormat(version))
                    if version == "V1-Tbad"
            ),
            "{source:?}"
        );
        txn.rollback().await.expect("rollback snapshot decode test");
    }

    #[crate::sqlx_test]
    async fn version_queries_decode_complete_records(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        crate::tenant::create_and_persist(
            TENANT_ORG.to_string(),
            Metadata {
                name: "Test Org".to_string(),
                description: String::new(),
                labels: HashMap::new(),
            },
            None,
            &mut txn,
        )
        .await?;
        let tenant = TENANT_ORG.parse()?;
        // `CURRENT_TIMESTAMP` is fixed for this transaction, including the `created` default.
        let created_at = sqlx::query_scalar("SELECT CURRENT_TIMESTAMP")
            .fetch_one(&mut *txn)
            .await?;
        let expected_initial = ExtensionServiceVersionInfo {
            service_id: ExtensionServiceId::new(),
            version: ConfigVersion::initial(),
            created: created_at,
            data: "initial pod definition".to_string(),
            observability: Some(ExtensionServiceObservability {
                configs: vec![ExtensionServiceObservabilityConfig {
                    name: Some("service logs".to_string()),
                    config: ExtensionServiceObservabilityConfigType::Logging(
                        ExtensionServiceObservabilityConfigTypeLogging {
                            path: "/var/log/service.log".to_string(),
                        },
                    ),
                }],
            }),
            has_credential: true,
            deleted: None,
        };
        let (_, created) = create(
            &mut txn,
            expected_initial.version,
            &expected_initial.service_id,
            &ExtensionServiceType::KubernetesPod,
            ExtensionServiceDeploymentType::DemandDriven,
            None,
            "pod-service",
            &tenant,
            None,
            &[],
            &expected_initial.data,
            None,
            expected_initial.observability.clone(),
            expected_initial.has_credential,
        )
        .await?;
        let version_change = expected_initial.version.incremental_change();
        let expected_updated = ExtensionServiceVersionInfo {
            version: version_change.new,
            data: "updated pod definition".to_string(),
            ..expected_initial.clone()
        };
        let (updated_service, updated) = update(
            &mut txn,
            expected_updated.service_id,
            None,
            None,
            &[],
            &expected_updated.data,
            expected_updated.observability.clone(),
            expected_updated.has_credential,
            version_change,
        )
        .await?;
        let latest =
            find_version_info_of_known_service(&mut txn, expected_updated.service_id, None).await?;
        // Only this transaction can see the service and both versions. An exact lookup
        // must return the requested older version, not the latest one.
        let older = find_version_info(
            &mut txn,
            expected_initial.service_id,
            Some(expected_initial.version),
        )
        .await?;
        let versions = find_versions_info(&mut txn, &expected_updated.service_id, None).await?;

        let expected_dpf = ExtensionServiceVersionInfo {
            service_id: ExtensionServiceId::new(),
            version: ConfigVersion::initial(),
            created: created_at,
            data: r#"{"chart":"updated"}"#.to_string(),
            observability: None,
            has_credential: false,
            deleted: None,
        };
        let (dpf_service, _) = create(
            &mut txn,
            expected_dpf.version,
            &expected_dpf.service_id,
            &ExtensionServiceType::DpfHelmChart,
            ExtensionServiceDeploymentType::DemandDriven,
            Some(DpuTarget::AllActive),
            "helm-service",
            &tenant,
            None,
            &[],
            r#"{"chart":"initial"}"#,
            Some("helm-service-v1"),
            None,
            false,
        )
        .await?;

        // Put the service in `Ready` so the in-place update can retain `V1`.
        let ready_version_change = dpf_service
            .status
            .controller_state
            .version
            .incremental_change();
        assert_eq!(
            try_update_controller_state(
                &mut txn,
                expected_dpf.service_id,
                ready_version_change.current,
                ready_version_change.new,
                &ExtensionServiceLifecycleState::Ready,
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        let (_, dpf_updated) = update_dpf_helm_chart_in_place(
            &mut txn,
            expected_dpf.service_id,
            None,
            None,
            &[],
            &expected_dpf.data,
            "helm-service-v1",
            expected_dpf.version,
            dpf_service.version_ctr,
            ready_version_change.new.incremental_change(),
        )
        .await?;

        for (operation, actual, expected) in [
            ("create", &created, &expected_initial),
            ("update", &updated, &expected_updated),
            ("find_version_info (exact)", &older, &expected_initial),
            (
                "find_version_info_of_known_service",
                &latest,
                &expected_updated,
            ),
            (
                "update_dpf_helm_chart_in_place",
                &dpf_updated,
                &expected_dpf,
            ),
        ] {
            assert_eq!(
                serde_json::to_value(actual)?,
                serde_json::to_value(expected)?,
                "{operation}"
            );
        }
        assert_eq!(
            serde_json::to_value(versions)?,
            serde_json::to_value([&expected_updated, &expected_initial])?,
            "find_versions_info returns complete versions in descending order"
        );

        soft_delete_versions(
            &mut txn,
            expected_updated.service_id,
            &[expected_updated.version],
        )
        .await?;
        let latest =
            find_version_info_of_known_service(&mut txn, expected_updated.service_id, None).await?;
        assert_eq!(
            serde_json::to_value(latest)?,
            serde_json::to_value(&expected_initial)?,
            "latest lookup falls back to the previous active version"
        );
        let deleted = find_version_info(
            &mut txn,
            expected_updated.service_id,
            Some(expected_updated.version),
        )
        .await
        .expect_err("an exact lookup excludes a deleted version");
        assert!(matches!(deleted, DatabaseError::NotFoundError {
            kind: "extension_service_version", id
        } if id == format!("{}/{}", expected_updated.service_id, expected_updated.version)));
        let versions = find_versions_info(&mut txn, &expected_updated.service_id, None).await?;
        assert_eq!(
            serde_json::to_value(versions)?,
            serde_json::to_value([expected_initial])?,
            "find_versions_info excludes deleted versions"
        );
        assert_eq!(
            soft_delete_service(
                &mut txn,
                expected_updated.service_id,
                updated_service.status.controller_state.version
            )
            .await?,
            Some(expected_updated.service_id)
        );
        // An active version remains, but the retired parent takes precedence.
        let retired = find_version_info(&mut txn, expected_updated.service_id, None)
            .await
            .expect_err("a retired service is not visible");
        assert!(matches!(retired, DatabaseError::NotFoundError {
            kind: "extension_service", id
        } if id == expected_updated.service_id.to_string()));
        txn.rollback().await?;
        Ok(())
    }
}
