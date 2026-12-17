// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Validate configured providers before Core commits pool bindings. This phase
//! can open PostgreSQL connections; registration follows the Core commit.

use std::collections::{BTreeMap, HashMap, HashSet};

use carbide_resource_pool::provider::ResourcePoolProvider;
use carbide_resource_pool::value::ResourcePoolEligibility;
use carbide_resource_pool::{PoolDefinitionSource, registration};
use carbide_resource_pool_postgres::PostgresProvider;
use eyre::WrapErr;
use model::resource_pool::{
    ResourcePoolBackendKind, ResourcePoolBinding, ResourcePoolDef, ResourcePoolSelection,
};
use sqlx::PgPool;

use super::{ResourcePoolMonitor, configured_providers};
use crate::cfg::resource_pool::{ResourcePoolBackendConfig, connect_postgres};

impl ResourcePoolMonitor {
    /// `prepare` selects one client per current or retained provider authority,
    /// opening PostgreSQL stores before the binding transaction. gRPC stays lazy.
    /// Current aliases take precedence. Listen-only startup leaves providers
    /// disconnected when none of their pools exist in Core.
    pub(crate) async fn prepare(
        database: PgPool,
        backends: &HashMap<String, ResourcePoolBackendConfig>,
        configured: &HashMap<String, ResourcePoolSelection>,
        source: PoolDefinitionSource,
        bindings: &[ResourcePoolBinding],
    ) -> eyre::Result<Self> {
        let mut clients = configured_providers(backends)?;
        let mut existing = HashSet::new();
        if matches!(source, PoolDefinitionSource::ListenOnly) {
            for pool in configured
                .values()
                .filter(|pool| pool.backend_kind.uses_provider())
            {
                // Only provider declarations need presence checks before selecting
                // a connection. Integrated inventory is classified in the registry.
                if db::resource_pool::pool_has_rows(&database, &pool.pool_name).await?
                    || db::resource_pool::stored_def(&database, &pool.pool_name)
                        .await?
                        .is_some()
                {
                    existing.insert(pool.pool_name.as_str());
                }
            }
        }
        let retained_pools: HashSet<_> = bindings
            .iter()
            .map(|binding| binding.pool_name.as_str())
            .collect();
        // Listen-only skips absent pools before their aliases can select a
        // connection for another pool sharing the same authority.
        let configured_pools: BTreeMap<_, _> = configured
            .iter()
            .filter(|(_, pool)| {
                !matches!(source, PoolDefinitionSource::ListenOnly)
                    || existing.contains(pool.pool_name.as_str())
                    || retained_pools.contains(pool.pool_name.as_str())
            })
            .collect();
        let mut authority_backends = BTreeMap::new();
        for pool in configured_pools.values() {
            if !pool.backend_kind.uses_provider() {
                continue;
            }
            let authority_id = &pool.authority_id;
            let pool_name = &pool.pool_name;
            let name = pool.backend_name.as_ref().ok_or_else(|| {
                eyre::eyre!(
                    "resource pool {pool_name:?} for authority {authority_id:?} has no backend name"
                )
            })?;
            let config = backends.get(name).ok_or_else(|| {
                eyre::eyre!("resource pool {pool_name:?} for authority {authority_id:?} requires backend {name:?}")
            })?;
            if let Some((kind, _, previous)) =
                authority_backends.insert(authority_id, (pool.backend_kind, name, config))
            {
                eyre::ensure!(
                    (kind, previous) == (pool.backend_kind, config),
                    "resource-pool authority {authority_id:?} selects conflicting backend configurations",
                );
            }
        }
        let current_authorities: HashSet<_> = authority_backends.keys().copied().collect();
        // A saved alias may have disappeared or been reused after a rename.
        // Search compatible retained bindings before declaring it unavailable.
        let mut missing_connections = Vec::new();
        for binding in bindings {
            if !binding.backend_kind.uses_provider() {
                continue;
            }
            if current_authorities.contains(&binding.authority_id) {
                let (kind, _, _) = authority_backends[&binding.authority_id];
                eyre::ensure!(
                    kind == binding.backend_kind,
                    "resource-pool authority {:?} selects different backend kinds",
                    binding.authority_id,
                );
            } else if let Some(name) = binding.backend_name.as_ref()
                && let Some(config) = backends.get(name)
                && match config {
                    ResourcePoolBackendConfig::Integrated => false,
                    ResourcePoolBackendConfig::Grpc { .. } => {
                        binding.backend_kind == ResourcePoolBackendKind::Grpc
                    }
                    ResourcePoolBackendConfig::Postgres { authority_id, .. } => {
                        binding.backend_kind == ResourcePoolBackendKind::Postgres
                            && authority_id == &binding.authority_id
                    }
                }
            {
                if let Some((kind, _, previous)) = authority_backends
                    .insert(&binding.authority_id, (binding.backend_kind, name, config))
                {
                    eyre::ensure!(
                        (kind, previous) == (binding.backend_kind, config),
                        "resource-pool authority {:?} has conflicting retained backend configurations",
                        binding.authority_id,
                    );
                }
            } else {
                missing_connections.push(binding);
            }
        }
        for binding in missing_connections {
            let Some((kind, _, _)) = authority_backends.get(&binding.authority_id) else {
                eyre::bail!(
                    "resource pool {:?} for authority {:?} requires backend {:?}",
                    binding.pool_name,
                    binding.authority_id,
                    binding.backend_name,
                );
            };
            eyre::ensure!(
                *kind == binding.backend_kind,
                "resource-pool authority {:?} selects different backend kinds",
                binding.authority_id,
            );
        }
        let mut authority_clients = HashMap::new();
        for (authority_id, (kind, name, config)) in authority_backends {
            let provider = match config {
                ResourcePoolBackendConfig::Integrated => {
                    eyre::bail!(
                        "resource-pool authority {authority_id:?} selects integrated backend {name:?}"
                    );
                }
                ResourcePoolBackendConfig::Grpc { .. } => {
                    eyre::ensure!(
                        kind == ResourcePoolBackendKind::Grpc,
                        "resource-pool backend {name:?} differs from its saved backend kind"
                    );
                    clients[name].clone()
                }
                ResourcePoolBackendConfig::Postgres {
                    authority_id: configured_authority,
                    database_url_file,
                } => {
                    eyre::ensure!(
                        kind == ResourcePoolBackendKind::Postgres,
                        "resource-pool backend {name:?} differs from its saved backend kind"
                    );
                    eyre::ensure!(
                        configured_authority == authority_id,
                        "PostgreSQL backend {name:?} has a different authority from its saved binding"
                    );
                    let store = connect_postgres(database_url_file)
                        .await
                        .wrap_err_with(|| format!("opening resource-pool backend {name:?}"))?;
                    ResourcePoolProvider::in_process(
                        ResourcePoolBackendKind::Postgres,
                        PostgresProvider::new(store, authority_id.clone())?,
                    )?
                }
            };
            clients.insert(name.clone(), provider.clone());
            authority_clients.insert(authority_id.clone(), provider);
        }
        Ok(Self::new(database, clients, authority_clients))
    }

    /// `preflight_new` rejects an unusable first declaration before Core freezes
    /// its binding and seed. Established pools keep their saved definitions.
    /// Describe is read-only; registration still saves the request before Define.
    pub(crate) async fn preflight_new(
        &self,
        configured: &HashMap<String, ResourcePoolSelection>,
        definitions: &HashMap<String, ResourcePoolDef>,
        fabric_definitions: &HashMap<String, ResourcePoolDef>,
        bindings: &[ResourcePoolBinding],
    ) -> eyre::Result<()> {
        let bound: HashSet<_> = bindings
            .iter()
            .map(|pool| pool.pool_name.as_str())
            .collect();
        let configured: BTreeMap<_, _> = configured.iter().collect();
        for (name, selection) in configured {
            if !selection.backend_kind.uses_provider() || bound.contains(name.as_str()) {
                continue;
            }
            let definition = definitions
                .get(name)
                .or_else(|| fabric_definitions.get(name))
                .ok_or_else(|| eyre::eyre!("resource pool {name:?} has no seed definition"))?;
            let eligibility = ResourcePoolEligibility::try_from(definition.clone())
                .wrap_err_with(|| format!("checking resource pool {name:?} seed"))?;
            if definitions.contains_key(name)
                && let Some(definition) = fabric_definitions.get(name)
            {
                ResourcePoolEligibility::try_from(definition.clone())
                    .wrap_err_with(|| format!("checking resource pool {name:?} fabric ranges"))?;
            }
            let backend = self
                .authority_clients
                .get(&selection.authority_id)
                .ok_or_else(|| eyre::eyre!("resource pool {name:?} has no prepared provider"))?;
            registration::preflight(backend, selection, &eligibility)
                .await
                .wrap_err_with(|| format!("checking resource pool {name:?} provider"))?;
        }
        Ok(())
    }
}
