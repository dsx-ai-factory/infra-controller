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

use std::collections::BTreeMap;
use std::sync::Arc;

use carbide_api_core::bootstrap::acquire_vault_import_work_lock;
use carbide_api_core::cfg::file::{
    BmcSiteWideRootSource, CarbideConfig, CertBackendKind, CredentialBackend, ImportSource,
    ProviderConfig, SecretsConfig, UfmAuthMode, UfmCredentialSource,
};
use carbide_api_core::secrets::{PostgresCredentialManager, SecretRouting, SecretsContext};
use carbide_kmip::KmipClientConfig;
use carbide_kms_provider::{
    DEFAULT_TRANSIT_MOUNT, IntegratedKmsProvider, KmipKmsProvider, KmsBackend, MultiKmsProvider,
    TransitKmsProvider,
};
use carbide_secrets::certificates::{Certificate, CertificateProvider};
use carbide_secrets::chained_reader::{
    BmcSiteWideRootV0BackendCredentialBlocker, NonBmcSiteWideRootV0CredentialReader,
    NonUfmCredentialReader, UfmBackendCredentialBlocker,
};
use carbide_secrets::credentials::{
    BmcCredentialType, BmcSiteWideRootV0CredentialMutationBlocker, CredentialKey,
    CredentialManager, CredentialPrefix, CredentialReader, CredentialWriter,
    UfmCredentialMutationBlocker,
};
use carbide_secrets::{
    CredentialConfig, ForgeVaultClient, MemoryCredentialStore, SecretsError, SpiffeIdentity,
    VaultConfig, create_certificate_provider, create_credential_manager_from, create_vault_client,
};
use db::work_lock_manager::{self, WorkLockManagerHandle};
use eyre::WrapErr;
use sqlx::postgres::PgSslMode;
use sqlx::{ConnectOptions, PgPool};
use sqlx_query_tracing::SQLX_STATEMENTS_LOG_LEVEL;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing_log::AsLog as _;

// Two connections are reserved outside the shared pool: one for WorkLockManager, so we can
// release locks properly even if the main pool is full, and one for the database readiness probe
// (`crate::readiness::dedicated_probe_pool`), so a busy shared pool cannot delay or fail /ready.
static RESERVED_CONNECTION_COUNT: usize = 2;

pub(crate) struct RuntimeResources {
    pub credential_manager: Arc<dyn CredentialManager>,
    pub certificate_provider: Arc<dyn CertificateProvider>,
    pub db_pool: PgPool,
    pub work_lock_manager_handle: WorkLockManagerHandle,
    pub secrets_context: Option<SecretsContext>,
}

type CredentialRuntimeParts = (
    Arc<dyn CredentialWriter>,
    Vec<Box<dyn CredentialReader>>,
    Option<SecretsContext>,
);

struct CertificateProviders {
    machine: Arc<dyn CertificateProvider>,
    ufm: Arc<dyn CertificateProvider>,
}

#[async_trait::async_trait]
impl CertificateProvider for CertificateProviders {
    async fn get_certificate(
        &self,
        unique_identifier: &str,
        alt_names: Option<String>,
        ttl: Option<String>,
    ) -> Result<Certificate, SecretsError> {
        // UFM issuance supplies DNS SANs; machine issuance supplies only its SPIFFE URI.
        let provider = if alt_names.is_some() {
            &self.ufm
        } else {
            &self.machine
        };
        provider
            .get_certificate(unique_identifier, alt_names, ttl)
            .await
    }
}

pub(crate) async fn setup_resources(
    carbide_config: &CarbideConfig,
    credential_config: &CredentialConfig,
    join_set: &mut JoinSet<()>,
    cancel_token: &CancellationToken,
    instrumentation: &carbide_instrument::Instrumentation,
) -> eyre::Result<RuntimeResources> {
    let vault_config = vault_config_for_site(&credential_config.vault, carbide_config);
    let credential_store = std::env::var("CARBIDE_CREDENTIAL_STORE").ok();
    let credential_store = credential_store.as_deref().unwrap_or("vault");

    // One vault client serves every credential vault role below. It is built
    // before anything else whenever a setting names it, so missing Vault
    // connection settings still fail the boot here; a site whose settings
    // name no shared Vault needs none.
    let vault_settings = shared_vault_settings(carbide_config, credential_store);
    let vault_client = if vault_settings.is_empty() {
        None
    } else {
        Some(
            create_vault_client(
                &vault_config,
                instrumentation.clone(),
                Some((join_set, cancel_token.clone())),
            )
            .wrap_err_with(|| {
                format!(
                    "vault connection settings are required by {}",
                    vault_settings.join(", ")
                )
            })?,
        )
    };
    let shared_vault = || {
        vault_client.clone().ok_or_else(|| {
            eyre::eyre!("a setting uses the shared vault client that shared_vault_settings omits")
        })
    };

    // Certificate vending is selected independently of the credential store.
    // SharedVault (the default) reuses `vault_client` (no second client or token
    // lease); a dedicated cert Vault decouples PKI issuance from credentials and
    // is fully explicit, never inheriting the credential Vault's env config. The
    // SPIFFE identity comes from the site-resolved credential Vault config so all
    // backends mint under the same identity namespace.
    let spiffe = SpiffeIdentity {
        trust_domain: vault_config.spiffe_trust_domain(),
        machine_base_path: vault_config.spiffe_machine_base_path(),
    };
    let mut vault_provider = || -> eyre::Result<Arc<dyn CertificateProvider>> {
        let cert_config = carbide_config.certificates.to_certificate_config()?;
        create_certificate_provider(
            &cert_config,
            vault_client.as_ref(),
            spiffe.clone(),
            instrumentation.clone(),
            Some((join_set, cancel_token.clone())),
        )
    };
    let certificate_provider: Arc<dyn CertificateProvider> =
        if let Some(config) = carbide_config.certificates.cert_manager_config()? {
            let tls = carbide_config.tls.as_ref().ok_or_else(|| {
                eyre::eyre!("cert-manager certificate issuance requires [tls] root_cafile_path")
            })?;
            let cert_manager_provider: Arc<dyn CertificateProvider> = Arc::new(
                cert_manager::CertManagerCertificateProvider::from_config(
                    config,
                    spiffe.clone(),
                    tls.root_cafile_path.clone().into(),
                )
                .await?,
            );
            match (
                carbide_config.certificates.use_cert_manager,
                carbide_config.certificates.use_cert_manager_ufm,
            ) {
                (true, true) => cert_manager_provider,
                (true, false) => Arc::new(CertificateProviders {
                    machine: cert_manager_provider,
                    ufm: vault_provider()?,
                }),
                (false, true) => Arc::new(CertificateProviders {
                    machine: vault_provider()?,
                    ufm: cert_manager_provider,
                }),
                (false, false) => unreachable!("cert-manager settings require an enabled flag"),
            }
        } else {
            vault_provider()?
        };

    let db_pool = connect_postgres(carbide_config).await?;
    let work_lock_manager_handle = work_lock_manager::start(
        join_set,
        db_pool.clone(),
        work_lock_manager::KeepaliveConfig::default(),
        instrumentation.clone(),
    )
    .await?;

    // Build the local-override readers. The config-file credential source, if
    // set, overrides the legacy environment-selected file source; env remains
    // opt-in through its legacy environment configuration. The backends
    // (postgres, vault) and the writer are chosen below.
    let local_overrides =
        local_credential_readers(carbide_config, credential_config, instrumentation).await?;

    // With a [secrets] section, the credential chain and write target come from
    // `backends`/`writer` -- generally defaulting to env -> file -> vault
    // writing to vault. The source policies under `[credentials]` can retain
    // that read order or select authoritative local/backend ownership for UFM
    // and site-wide BMC root version 0. The one-time vault import is independent:
    // it runs iff `import_from` is set. Without the section, the store comes from
    // CARBIDE_CREDENTIAL_STORE: vault (the default), or an in-memory store for
    // development and testing.
    let (writer, chain, secrets_context): CredentialRuntimeParts = if let Some(secrets_config) =
        &carbide_config.secrets
    {
        // Reject a nonsensical backends list before anything with side effects
        // runs (KMS task setup, the one-time vault import): a config error
        // should fail the boot cleanly, not after a partial, hard-to-undo
        // import that has already written the completion marker.
        carbide_api_core::secrets::validate_backends(&secrets_config.backends)?;
        let routing = SecretRouting::from_config(&secrets_config.routing)
            .map_err(eyre::Report::new)
            .wrap_err("secrets routing configuration")?;
        let kms = build_kms_backend(
            secrets_config,
            &vault_config,
            &routing,
            join_set,
            cancel_token,
            instrumentation,
        )
        .await?;
        let pg_manager = Arc::new(PostgresCredentialManager::new(
            db_pool.clone(),
            routing.clone(),
            kms.clone(),
            instrumentation.clone(),
        ));
        tracing::info!(
            active_provider = %secrets_config.kms.active,
            backends = ?secrets_config.backends,
            writer = ?secrets_config.writer,
            "Postgres secrets backend configured"
        );

        // New writes all go to `writer`, but reads take the first backend in
        // `backends` that holds the path -- first-match-wins, evaluated per path.
        // So unless `writer` is the highest-priority backend, a write can be
        // shadowed: if a higher-priority backend also holds that path, reads keep
        // returning its value and never reach the writer's. E.g. with
        // backends = [vault, postgres] and writer = postgres, a path that exists
        // in both reads vault's value until vault's copy of that path is
        // removed (a read-after-write gap). The same gap exists when `writer`
        // is not in `backends` at all. Both reduce to "writer isn't the top
        // backend." We allow it -- a deliberate shadow-write is a valid, if
        // advanced, setup -- but warn so an accidental one is visible.
        if secrets_config.backends.first() != Some(&secrets_config.writer) {
            tracing::warn!(
                writer = ?secrets_config.writer,
                backends = ?secrets_config.backends,
                "secrets writer's backend is not the highest-priority backend: a write to a path a \
                 higher-priority backend also holds is shadowed on read until that copy is removed \
                 (read-after-write gap)"
            );
        }

        // A one-time bulk import from vault, only when the operator asks for
        // one. Independent of backends/writer.
        if secrets_config.import_from == Some(ImportSource::Vault) {
            import_vault_secrets_once(
                &db_pool,
                &work_lock_manager_handle,
                VaultImportOptions {
                    secrets: secrets_config,
                    exclude_ufm: carbide_config
                        .credentials
                        .uses_authoritative_local_ufm_credentials(),
                    exclude_bmc_site_wide_root_v0: carbide_config
                        .credentials
                        .uses_authoritative_local_bmc_site_wide_root(),
                },
                &routing,
                kms.as_ref(),
                shared_vault()?.as_ref(),
                cancel_token,
            )
            .await?;
        }

        // Read order: the always-first local overrides, then the configured
        // backends in the operator's chosen order (first match wins). The write
        // target is the single backend `writer` names. (`backends` was
        // validated at the top of this branch, before any side effects.)
        let backend_readers = secrets_config
            .backends
            .iter()
            .map(|backend| -> eyre::Result<Box<dyn CredentialReader>> {
                Ok(match backend {
                    CredentialBackend::Postgres => Box::new(pg_manager.clone()),
                    CredentialBackend::Vault => Box::new(shared_vault()?),
                })
            })
            .collect::<eyre::Result<Vec<_>>>()?;
        let chain = local_overrides.into_iter().chain(backend_readers).collect();
        let writer: Arc<dyn CredentialWriter> = match secrets_config.writer {
            CredentialBackend::Vault => shared_vault()?,
            CredentialBackend::Postgres => pg_manager,
        };
        (writer, chain, Some(SecretsContext { routing, kms }))
    } else {
        let store: Arc<dyn CredentialManager> = match credential_store {
            "vault" => shared_vault()?,
            "memory" => Arc::new(MemoryCredentialStore::default()),
            other => {
                return Err(eyre::eyre!(
                    "invalid CARBIDE_CREDENTIAL_STORE value {other:?}: expected \"vault\" or \"memory\""
                ));
            }
        };
        // env -> file -> the configured store; nothing from [secrets] applies.
        // The local UFM blocker, when configured, stops before the store.
        let chain = local_overrides
            .into_iter()
            .chain(std::iter::once(
                Box::new(store.clone()) as Box<dyn CredentialReader>
            ))
            .collect();
        (store, chain, None)
    };
    // Apply the UFM mutation policy once, after selecting either persistent
    // writer path, so the two setup branches cannot drift apart.
    let writer = credential_writer_with_local_source_policies(carbide_config, writer);
    let credential_manager = create_credential_manager_from(writer, chain);

    Ok(RuntimeResources {
        credential_manager,
        certificate_provider,
        db_pool,
        work_lock_manager_handle,
        secrets_context,
    })
}

/// Vault machine PKI URI SANs must match `[auth.trust]` when site auth config is present.
fn vault_config_for_site(vault: &VaultConfig, carbide_config: &CarbideConfig) -> VaultConfig {
    let mut config = vault.clone();
    if let Some(trust) = carbide_config
        .auth
        .as_ref()
        .and_then(|auth| auth.trust.as_ref())
    {
        config.spiffe_trust_domain = Some(trust.spiffe_trust_domain.clone());
        config.spiffe_machine_base_path = Some(trust.spiffe_machine_base_path.clone());
    }
    config
}

/// Names every setting that stores, imports, or issues through the shared
/// credential Vault client. Startup builds that client, and so needs the Vault
/// connection settings, exactly when this is non-empty. `import_from = "vault"`
/// counts even after the import has completed, so the requirement follows from
/// the configuration alone.
fn shared_vault_settings(
    carbide_config: &CarbideConfig,
    credential_store: &str,
) -> Vec<&'static str> {
    let mut settings = Vec::new();
    match &carbide_config.secrets {
        Some(secrets) => {
            if secrets.backends.contains(&CredentialBackend::Vault) {
                settings.push("[secrets] backends");
            }
            if secrets.writer == CredentialBackend::Vault {
                settings.push("[secrets] writer");
            }
            if secrets.import_from == Some(ImportSource::Vault) {
                settings.push("[secrets] import_from");
            }
        }
        None if credential_store == "vault" => {
            settings.push("the vault credential store (no [secrets] section)");
        }
        None => {}
    }
    let certificates = &carbide_config.certificates;
    if !(certificates.use_cert_manager && certificates.use_cert_manager_ufm)
        && certificates.backend == CertBackendKind::SharedVault
    {
        settings.push("[certificates] backend");
    }
    settings
}

/// Configure and create a postgres connection pool
///
/// This connects to the database to verify settings
async fn connect_postgres(config: &CarbideConfig) -> eyre::Result<PgPool> {
    validate_database_pool_durations([
        (
            "database_pool_acquire_timeout",
            config.database_pool_acquire_timeout,
        ),
        (
            "database_pool_idle_timeout",
            config.database_pool_idle_timeout,
        ),
        (
            "database_pool_max_lifetime",
            config.database_pool_max_lifetime,
        ),
    ])?;

    // We need logs to be enabled at least at `INFO` level. Otherwise
    // our global logging filter would reject the logs before they get injected
    // into the `SqlxQueryTracing` layer.
    let mut options = crate::postgres_connect_options(&config.database_url)?
        .log_statements(SQLX_STATEMENTS_LOG_LEVEL.as_log().to_level_filter());
    // The integration test opts out of TLS enforcement.
    if let Some(tls_config) = &config.tls
        && std::env::var("DISABLE_TLS_ENFORCEMENT").is_err()
    {
        tracing::info!("using TLS for postgres connection.");
        options = options
            // TODO: move this to VerifyFull once it actually works.
            .ssl_mode(PgSslMode::Require)
            .ssl_root_cert(&tls_config.root_cafile_path);
    }

    let max_connections = config
        .max_database_connections
        .saturating_sub(RESERVED_CONNECTION_COUNT as u32);
    if max_connections == 0 {
        eyre::bail!(
            "config.max_database_connections is too small to accommodate reserved connections: must be greater than {RESERVED_CONNECTION_COUNT}"
        );
    }

    let pool_options = db::writable_pool_options()
        .max_connections(max_connections)
        // Lifecycle settings are operator-configurable; each `database_pool_*`
        // config field documents what it bounds. The defaults are sqlx's own,
        // so exposing them changes no behavior -- tuning belongs to the site.
        .acquire_timeout(config.database_pool_acquire_timeout)
        .idle_timeout(Some(config.database_pool_idle_timeout))
        .max_lifetime(Some(config.database_pool_max_lifetime));

    connect_with_retry(pool_options, options, config.database_startup_retry_timeout).await
}

/// Establish the initial database connection, retrying with bounded
/// exponential backoff for up to `retry_timeout` instead of failing on the
/// first error. A transient outage (failover, rolling upgrade, DNS blip)
/// that clears within the window no longer takes the whole process down;
/// a genuinely unreachable database still fails once the window elapses.
///
/// Each attempt itself is capped by whatever time remains in the window
/// (independent of `database_pool_acquire_timeout`), so a single slow or
/// hanging attempt -- e.g. a DNS lookup that never returns -- can't run
/// the total past `retry_timeout`. Once the window is exhausted, no further
/// attempt is even started -- the last error is returned as-is, so a
/// connection that happens to become ready in that same instant doesn't
/// count as succeeding within a window that's already closed. `retry_timeout`
/// of zero attempts the connection exactly once, unbounded by this function
/// (matching the old behavior, subject only to the pool's own
/// `acquire_timeout`).
async fn connect_with_retry(
    pool_options: sqlx::pool::PoolOptions<sqlx::Postgres>,
    connect_options: sqlx::postgres::PgConnectOptions,
    retry_timeout: std::time::Duration,
) -> eyre::Result<PgPool> {
    const INITIAL_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
    const MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

    // Runs one attempt, bounded to `remaining` (`None` for a zero
    // `retry_timeout`, meaning unbounded here).
    async fn try_connect(
        pool_options: &sqlx::pool::PoolOptions<sqlx::Postgres>,
        connect_options: &sqlx::postgres::PgConnectOptions,
        remaining: Option<std::time::Duration>,
    ) -> Result<PgPool, sqlx::Error> {
        let attempt = pool_options.clone().connect_with(connect_options.clone());
        match remaining {
            Some(remaining) => tokio::time::timeout(remaining, attempt)
                .await
                .unwrap_or(Err(sqlx::Error::PoolTimedOut)),
            None => attempt.await,
        }
    }

    let start = std::time::Instant::now();
    let mut retry_delay = INITIAL_RETRY_DELAY;
    let time_remaining = |elapsed: std::time::Duration| {
        (!retry_timeout.is_zero()).then(|| retry_timeout.saturating_sub(elapsed))
    };

    let mut error = match try_connect(
        &pool_options,
        &connect_options,
        time_remaining(start.elapsed()),
    )
    .await
    {
        Ok(pool) => return Ok(pool),
        Err(error) => error,
    };

    while !retry_timeout.is_zero() && start.elapsed() < retry_timeout {
        let elapsed = start.elapsed();
        tracing::warn!(
            %error,
            elapsed_secs = elapsed.as_secs_f64(),
            retry_in_secs = retry_delay.as_secs_f64(),
            "failed to connect to postgres at startup, retrying"
        );
        tokio::time::sleep(retry_delay.min(retry_timeout.saturating_sub(elapsed))).await;
        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);

        // The sleep above may have used up the rest of the window. Only
        // attempt again if time actually remains -- otherwise stop without
        // touching `error`, so a window that closes mid-sleep still reports
        // the real error from the last actual attempt instead of a
        // synthetic "out of time" one that would obscure it.
        let Some(remaining) = time_remaining(start.elapsed()).filter(|r| !r.is_zero()) else {
            break;
        };
        error = match try_connect(&pool_options, &connect_options, Some(remaining)).await {
            Ok(pool) => return Ok(pool),
            Err(error) => error,
        };
    }

    let elapsed = start.elapsed();
    tracing::warn!(
        %error,
        elapsed_secs = elapsed.as_secs_f64(),
        "failed to connect to postgres at startup, giving up"
    );
    Err(error).wrap_err_with(|| {
        if retry_timeout.is_zero() {
            "failed to connect to postgres".to_string()
        } else {
            format!("failed to connect to postgres after retrying for {elapsed:.0?}")
        }
    })
}

fn validate_database_pool_durations(
    durations: [(&str, std::time::Duration); 3],
) -> eyre::Result<()> {
    for (name, value) in durations {
        if value.is_zero() {
            eyre::bail!("{name} must be greater than zero");
        }
    }
    Ok(())
}

async fn local_credential_readers(
    carbide_config: &CarbideConfig,
    credential_config: &CredentialConfig,
    instrumentation: &carbide_instrument::Instrumentation,
) -> eyre::Result<Vec<Box<dyn CredentialReader>>> {
    let env_reader: Option<Box<dyn CredentialReader>> = if credential_config.env.enabled() {
        Some(Box::new(
            carbide_secrets::local_credentials::EnvCredentials::new(credential_config.env.clone())?,
        ))
    } else {
        None
    };
    let file_config = file_credentials_config(carbide_config, credential_config);
    let file_reader: Option<Box<dyn CredentialReader>> = if file_config.enabled() {
        Some(Box::new(
            carbide_secrets::local_credentials::FileCredentialsWatcher::new(
                file_config,
                instrumentation.clone(),
            )
            .await?,
        ))
    } else {
        None
    };
    let mut local_readers: Vec<Box<dyn CredentialReader>> =
        [env_reader, file_reader].into_iter().flatten().collect();
    let mut local_readers = match carbide_config.credentials.ufm_source {
        UfmCredentialSource::LocalFirst => local_readers,
        UfmCredentialSource::Backend => {
            let local_chain = carbide_secrets::ChainedCredentialReader::from(local_readers);
            vec![Box::new(NonUfmCredentialReader::new(local_chain)) as Box<dyn CredentialReader>]
        }
        UfmCredentialSource::Local => {
            validate_local_ufm_credentials(carbide_config, &local_readers).await?;
            tracing::info!(
                "local environment/file sources own UFM credentials; persistent backend access is \
                 disabled"
            );
            local_readers.push(Box::new(UfmBackendCredentialBlocker));
            local_readers
        }
    };

    match carbide_config.credentials.bmc_site_wide_root_source {
        BmcSiteWideRootSource::LocalFirst => Ok(local_readers),
        BmcSiteWideRootSource::Backend => {
            let local_chain = carbide_secrets::ChainedCredentialReader::from(local_readers);
            Ok(vec![
                Box::new(NonBmcSiteWideRootV0CredentialReader::new(local_chain))
                    as Box<dyn CredentialReader>,
            ])
        }
        BmcSiteWideRootSource::Local => {
            tracing::info!(
                "local environment/file sources own site-wide BMC root version 0; persistent \
                 backend access is disabled for that credential"
            );
            local_readers.push(Box::new(BmcSiteWideRootV0BackendCredentialBlocker));
            Ok(local_readers)
        }
    }
}

async fn validate_local_ufm_credentials(
    carbide_config: &CarbideConfig,
    local_readers: &[Box<dyn CredentialReader>],
) -> eyre::Result<()> {
    if !carbide_config
        .ib_config
        .as_ref()
        .is_some_and(|config| config.enabled)
    {
        return Ok(());
    }
    for (fabric, definition) in &carbide_config.ib_fabrics {
        // Explicit certificate authentication has no credential prerequisite.
        if definition.auth == Some(UfmAuthMode::ClientCertificate) {
            continue;
        }
        let key = carbide_secrets::credentials::CredentialKey::UfmAuth {
            fabric: fabric.clone(),
        };
        // Validate the first local entry only, matching runtime reader-chain precedence.
        let mut local_credentials = None;
        for reader in local_readers {
            if let Some(credentials) = reader.get_credentials(&key).await? {
                local_credentials = Some(credentials);
                break;
            }
        }
        let Some(local_credentials) = local_credentials else {
            return Err(SecretsError::UfmCredentialReadBlocked {
                fabric: fabric.clone(),
            }
            .into());
        };
        let carbide_secrets::credentials::Credentials::UsernamePassword { password, .. } =
            local_credentials;
        if definition.auth == Some(UfmAuthMode::Token) && password.trim().is_empty() {
            return Err(eyre::eyre!(
                "UFM fabric {fabric:?} sets auth = \"token\", but its local UFM credential has an \
                 empty password"
            ));
        }
    }
    Ok(())
}

fn file_credentials_config(
    carbide_config: &CarbideConfig,
    credential_config: &CredentialConfig,
) -> carbide_secrets::FileCredentialsConfig {
    carbide_config
        .credentials
        .file
        .as_ref()
        .map(|file| carbide_secrets::FileCredentialsConfig {
            enabled: Some(true),
            path: Some(file.path.clone()),
            poll_interval: Some(file.poll_interval),
        })
        .unwrap_or_else(|| credential_config.file.clone())
}

fn credential_writer_with_local_source_policies(
    carbide_config: &CarbideConfig,
    mut writer: Arc<dyn CredentialWriter>,
) -> Arc<dyn CredentialWriter> {
    if carbide_config
        .credentials
        .uses_authoritative_local_ufm_credentials()
    {
        writer = Arc::new(UfmCredentialMutationBlocker::new(writer));
    }
    if carbide_config
        .credentials
        .uses_authoritative_local_bmc_site_wide_root()
    {
        writer = Arc::new(BmcSiteWideRootV0CredentialMutationBlocker::new(writer));
    }
    writer
}

/// Build the KMS stack from the `[secrets.kms]` config: construct every
/// named provider, check the routed KEKs against them, and combine them so
/// the active provider wraps DEKs for new writes while any provider can
/// unwrap rows recorded with its kek_ids.
async fn build_kms_backend(
    config: &SecretsConfig,
    vault_config: &VaultConfig,
    routing: &SecretRouting,
    join_set: &mut JoinSet<()>,
    cancel_token: &CancellationToken,
    instrumentation: &carbide_instrument::Instrumentation,
) -> eyre::Result<Arc<dyn KmsBackend>> {
    // BTreeMap so the provider list below has a stable order -- with
    // duplicate kek_ids rejected, order never decides which provider
    // unwraps, but stable beats arbitrary if that invariant ever slips.
    let mut built: BTreeMap<String, Arc<dyn KmsBackend>> = BTreeMap::new();
    for (name, provider_config) in &config.kms.providers {
        let provider: Arc<dyn KmsBackend> = match provider_config {
            ProviderConfig::Integrated { keys } => Arc::new(
                IntegratedKmsProvider::from_config(keys)
                    .map_err(eyre::Report::new)
                    .wrap_err_with(|| format!("KMS provider {name:?} key configuration"))?,
            ),
            ProviderConfig::Transit {
                keys,
                transit_mount,
            } => {
                // The same address, CA trust, and timeout ForgeVaultClient
                // connects with -- a bare vaultrs client only trusts public
                // roots and fails TLS against a site-CA-signed vault.
                let settings = carbide_secrets::create_raw_vault_client_settings(vault_config)
                    .wrap_err(
                        "building the transit KMS vault client (transit requires a static \
                         VAULT_TOKEN; the kubernetes service-account login flow is not \
                         supported for transit yet)",
                    )?;
                let client = Arc::new(
                    vaultrs::client::VaultClient::new(settings)
                        .map_err(|error| eyre::eyre!("vault client: {error}"))?,
                );
                let provider = TransitKmsProvider::new(
                    client,
                    transit_mount
                        .as_deref()
                        .unwrap_or(DEFAULT_TRANSIT_MOUNT)
                        .to_string(),
                    keys.clone(),
                    instrumentation.clone(),
                );
                join_set
                    .build_task()
                    .name("transit_kms_token_renewal")
                    .spawn(
                        provider.run_token_renewal(cancel_token.clone(), instrumentation.clone()),
                    )?;
                Arc::new(provider)
            }
            ProviderConfig::Kmip {
                endpoint,
                server_name,
                ca_bundle,
                client_cert,
                client_key,
                keys,
                connect_timeout,
                request_timeout,
            } => {
                let client_config = KmipClientConfig {
                    endpoint: endpoint.clone(),
                    server_name: server_name.clone(),
                    ca_bundle: ca_bundle.clone(),
                    client_cert: client_cert.clone(),
                    client_key: client_key.clone(),
                    connect_timeout: *connect_timeout,
                    request_timeout: *request_timeout,
                };
                // Connects now and verifies the server and every key before
                // any DEK is wrapped; an unreachable server or an unqualified
                // key fails the boot with a message that names the field.
                let provider =
                    KmipKmsProvider::connect(client_config, keys.clone(), instrumentation.clone())
                        .await
                        .map_err(eyre::Report::new)
                        .wrap_err_with(|| format!("KMS provider {name:?}"))?;
                Arc::new(provider)
            }
        };
        tracing::info!(name = %name, "initialized KMS provider");
        built.insert(name.clone(), provider);
    }

    let active = built
        .get(&config.kms.active)
        .ok_or_else(|| {
            eyre::eyre!(
                "active KMS provider {:?} not found; configured providers: {:?}",
                config.kms.active,
                built.keys().collect::<Vec<_>>()
            )
        })?
        .clone();

    // Check the config against itself now, while a mismatch is a config
    // mistake. Found at runtime instead, a missing key is a write failure
    // on whichever credential first routes to it, and a duplicated key
    // makes unwraps depend on provider order.
    //
    // Every routed KEK must exist in the active provider, because all new
    // DEK wraps go through it. And no KEK may exist in two providers --
    // checked across every configured KEK, not just the routed ones,
    // because rows wrapped by a rotated-out KEK still unwrap through
    // whichever provider has it.
    for (prefix, kek_id) in routing.routes() {
        if !active.can_decrypt_kek(kek_id) {
            return Err(eyre::eyre!(
                "routing assigns {kek_id:?} (prefix {prefix:?}), but the active KMS provider {:?} does not have that key",
                config.kms.active
            ));
        }
    }

    let mut owners: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for (name, provider) in &built {
        // Dedup within a provider first: a transit key list can repeat a
        // name, and that is harmless, not "two providers".
        let mut kek_ids = provider.kek_ids();
        kek_ids.sort();
        kek_ids.dedup();
        for kek_id in kek_ids {
            owners.entry(kek_id).or_default().push(name);
        }
    }
    for (kek_id, owners) in owners {
        if owners.len() > 1 {
            return Err(eyre::eyre!(
                "kek_id {kek_id:?} exists in more than one KMS provider ({owners:?}); unwraps would be ambiguous"
            ));
        }
    }

    Ok(Arc::new(MultiKmsProvider::new(
        active,
        built.into_values().collect(),
    )))
}

/// Run the one-time vault import, skipping if the completion marker is
/// already written. The caller gates this on `import_from` (a fresh site
/// simply omits it), so by the time we are here an import is wanted.
///
/// The import either completes before this process serves traffic, or the
/// process does not start: enumeration is strict (any vault list or read
/// failure aborts the boot), and an empty enumeration aborts too, because
/// an empty vault on a site configured to import from it is far more
/// likely a vault problem than a truly empty vault. A genuinely fresh
/// site simply omits `import_from`. Keeping it strict gives a clean,
/// all-or-nothing bulk copy with no half-imported state to reason about.
///
/// This is orthogonal to the reader chain and writer: an import seeds
/// Postgres with eligible Vault secrets, but the read order and write target
/// stay exactly as `backends` / `writer` set them -- importing changes neither.
/// UFM paths and site-wide BMC root version 0 are ineligible while local
/// sources own them, so the import cannot bypass either ownership boundary.
///
/// Rolling upgrades still need care once writes move to Postgres: a replica
/// running an older config can write rotated credentials to its own writer,
/// where they are stranded. Site-explorer credential rotation is the writer
/// to worry about; keep it disabled until the whole fleet runs a consistent
/// config.
///
/// During a rolling upgrade, the fenced transaction also takes the marker
/// advisory lock used by the old session-lock importer. Healthy old and new
/// importer sessions therefore serialize even though only the new replicas use
/// `WorkLockManager`. The old implementation cannot be fenced if its detached
/// lock session dies while its importer keeps running, so deploy this code to
/// every API replica before starting an import on a site without the marker.
///
/// Normal returns and errors wait for the manager to release the work lock; a
/// hard crash falls back to its lease expiry. Vault and KMS work is prepared
/// before the transaction atomically commits every secret plus the marker, so
/// an expired owner cannot write after a replacement takes over.
struct VaultImportOptions<'a> {
    secrets: &'a SecretsConfig,
    exclude_ufm: bool,
    exclude_bmc_site_wide_root_v0: bool,
}

async fn import_vault_secrets_once(
    db_pool: &PgPool,
    work_lock_manager: &WorkLockManagerHandle,
    options: VaultImportOptions<'_>,
    routing: &SecretRouting,
    kms: &dyn KmsBackend,
    vault_client: &ForgeVaultClient,
    cancel_token: &CancellationToken,
) -> eyre::Result<()> {
    if is_import_complete(db_pool).await? {
        tracing::info!("Vault import already completed");
        return Ok(());
    }

    // Several replicas can boot against the same empty database at once.
    // The work lock coordinates healthy replicas without keeping a dedicated
    // database session open across Vault and KMS calls. Waiters keep checking
    // the permanent marker so they can finish as soon as the importer writes it.
    let Some(work_lock) =
        acquire_vault_import_work_lock(db_pool, work_lock_manager, cancel_token).await?
    else {
        tracing::info!("Vault import completed by another replica");
        return Ok(());
    };

    let import_result: eyre::Result<()> = async {
        // Strict enumeration: any list or read failure aborts the boot rather
        // than importing a subset and recording it as complete. The marker is
        // permanent, so a partial import here would be silent credential loss.
        let excluded_prefixes = if options.exclude_ufm {
            &[CredentialPrefix::UfmAuth][..]
        } else {
            &[]
        };
        // The vault-token-refresh probe path is always excluded regardless
        // of `excluded_prefixes` (see `vault_path_exclusion`), but that
        // exclusion never sets `excluded_prefix_found`: the probe exists on
        // every site that has ever authenticated to Vault, so counting it
        // here would let a genuinely empty or misconfigured import source
        // pass the empty-vault guard in `validate_vault_import_selection`
        // below and permanently record nothing.
        let bmc_site_wide_root_v0_path = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        }
        .to_key_str();
        let excluded_paths = if options.exclude_bmc_site_wide_root_v0 {
            vec![bmc_site_wide_root_v0_path.as_ref()]
        } else {
            Vec::new()
        };
        let (secrets, excluded_ufm_prefix_found, excluded_bmc_site_wide_root_v0) = vault_client
            .get_secrets_strict_excluding(excluded_prefixes, &excluded_paths)
            .await
            .map_err(eyre::Report::from)
            .wrap_err("enumerate vault secrets for import")?;
        let excluded_local_credential_found =
            excluded_ufm_prefix_found || excluded_bmc_site_wide_root_v0;
        validate_vault_import_selection(secrets.len(), excluded_local_credential_found)?;

        tracing::info!(
            import_secret_count = secrets.len(),
            excluded_ufm_prefix_found,
            excluded_bmc_site_wide_root_v0,
            approach = ?options.secrets.import_approach,
            "Importing secrets from vault"
        );
        let stats = carbide_api_core::secrets::import_vault_secrets(
            db_pool,
            &work_lock,
            routing,
            kms,
            &secrets,
            options.secrets.import_approach,
        )
        .await
        .map_err(eyre::Report::new)
        .wrap_err("vault secret import")?;
        match stats {
            carbide_api_core::secrets::ImportResult::Completed { imported, skipped } => {
                tracing::info!(
                    imported_secret_count = imported,
                    skipped_secret_count = skipped,
                    "Vault secret import completed"
                );
            }
            carbide_api_core::secrets::ImportResult::AlreadyComplete => {
                tracing::info!("Vault import completed by another replica");
            }
        }

        Ok(())
    }
    .await;

    match (import_result, work_lock.release().await) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(import_error), Ok(())) => Err(import_error),
        (Ok(()), Err(release_error)) => {
            tracing::warn!(
                error = %release_error,
                "Vault import committed but its work lock could not be released"
            );
            Ok(())
        }
        (Err(import_error), Err(release_error)) => {
            tracing::warn!(
                error = %release_error,
                "Vault import failed and its work lock could not be released"
            );
            Err(import_error)
        }
    }
}

fn validate_vault_import_selection(
    eligible_secret_count: usize,
    excluded_prefix_found: bool,
) -> eyre::Result<()> {
    if eligible_secret_count == 0 && !excluded_prefix_found {
        return Err(eyre::eyre!(
            "vault enumeration returned no secrets; refusing to record an import from an empty vault. if this site really has no vault secrets, remove import_from from the [secrets] config; otherwise fix vault and restart"
        ));
    }

    Ok(())
}

async fn is_import_complete(db_pool: &PgPool) -> eyre::Result<bool> {
    carbide_api_core::secrets::is_vault_import_complete(db_pool)
        .await
        .map_err(eyre::Report::new)
        .wrap_err("check vault import status")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use carbide_secrets::credentials::{CredentialKey, Credentials};
    use serial_test::serial;

    use super::*;

    struct TestCertificateProvider(&'static str);

    #[async_trait::async_trait]
    impl CertificateProvider for TestCertificateProvider {
        async fn get_certificate(
            &self,
            unique_identifier: &str,
            alt_names: Option<String>,
            ttl: Option<String>,
        ) -> Result<Certificate, SecretsError> {
            assert_eq!(unique_identifier, "test-identifier");
            assert_eq!(ttl.as_deref(), Some("720h"));
            Ok(Certificate {
                public_key: self.0.as_bytes().to_vec(),
                issuing_ca: alt_names.unwrap_or_default().into_bytes(),
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn certificate_providers_route_machine_and_ufm_requests() {
        let provider = CertificateProviders {
            machine: Arc::new(TestCertificateProvider("machine-provider")),
            ufm: Arc::new(TestCertificateProvider("ufm-provider")),
        };
        for (name, alt_names, expected_provider) in [
            ("machine SPIFFE request", None, "machine-provider"),
            ("UFM DNS request", Some("ufm.example.com"), "ufm-provider"),
        ] {
            let certificate = provider
                .get_certificate(
                    "test-identifier",
                    alt_names.map(String::from),
                    Some("720h".into()),
                )
                .await
                .unwrap();
            assert_eq!(
                certificate.public_key,
                expected_provider.as_bytes(),
                "{name}"
            );
            assert_eq!(
                certificate.issuing_ca,
                alt_names.unwrap_or_default().as_bytes(),
                "{name}: DNS SANs are preserved"
            );
        }
    }

    #[test]
    fn vault_import_allows_an_excluded_only_source() {
        for (name, eligible_secret_count, excluded_prefix_found, expected_ok) in [
            ("empty vault", 0, false, false),
            ("only excluded UFM credentials", 0, true, true),
            ("eligible credentials", 1, false, true),
        ] {
            assert_eq!(
                validate_vault_import_selection(eligible_secret_count, excluded_prefix_found)
                    .is_ok(),
                expected_ok,
                "{name}"
            );
        }
    }

    /// `[secrets]` backends, writer, and import source, or `None` for no section.
    type SecretsSelection = Option<(
        Vec<CredentialBackend>,
        CredentialBackend,
        Option<ImportSource>,
    )>;
    /// `[certificates]` `use_cert_manager`, `use_cert_manager_ufm`, and `backend`.
    type CertificatesSelection = (bool, bool, CertBackendKind);

    const CERT_MANAGER: CertificatesSelection = (true, true, CertBackendKind::SharedVault);
    const DEDICATED_VAULT: CertificatesSelection = (false, false, CertBackendKind::DedicatedVault);
    const SHARED_VAULT_FOR_UFM: CertificatesSelection = (true, false, CertBackendKind::SharedVault);

    fn vault_selection_config(
        secrets: SecretsSelection,
        (use_cert_manager, use_cert_manager_ufm, backend): CertificatesSelection,
    ) -> CarbideConfig {
        let mut config = carbide_api_core::test_support::default_config::get();
        config.secrets = secrets.map(|(backends, writer, import_from)| SecretsConfig {
            kms: carbide_api_core::cfg::file::KmsConfig {
                active: "local".to_string(),
                providers: Default::default(),
            },
            routing: [("/".to_string(), "kek".to_string())].into(),
            backends,
            writer,
            import_from,
            import_approach: Default::default(),
        });
        config.certificates.use_cert_manager = use_cert_manager;
        config.certificates.use_cert_manager_ufm = use_cert_manager_ufm;
        config.certificates.backend = backend;
        config
    }

    #[test]
    fn shared_vault_settings_name_each_setting_that_selects_it() {
        use CredentialBackend::{Postgres, Vault};

        carbide_test_support::value_scenarios!(
            run = |(secrets, certificates, credential_store): (SecretsSelection, CertificatesSelection, &str)| {
                shared_vault_settings(&vault_selection_config(secrets, certificates), credential_store)
            };
            "settings that name no shared vault select none" {
                (Some((vec![Postgres], Postgres, None)), CERT_MANAGER, "vault") => Vec::<&str>::new(),
                (Some((vec![Postgres], Postgres, None)), DEDICATED_VAULT, "vault") => Vec::<&str>::new(),
                (None, CERT_MANAGER, "memory") => Vec::<&str>::new(),
            }
            "each setting that names the shared vault is reported" {
                (Some((vec![Vault, Postgres], Postgres, None)), CERT_MANAGER, "vault") => vec!["[secrets] backends"],
                (Some((vec![Postgres], Vault, None)), CERT_MANAGER, "vault") => vec!["[secrets] writer"],
                (Some((vec![Postgres], Postgres, Some(ImportSource::Vault))), CERT_MANAGER, "vault") => vec!["[secrets] import_from"],
                (None, CERT_MANAGER, "vault") => vec!["the vault credential store (no [secrets] section)"],
                (Some((vec![Postgres], Postgres, None)), SHARED_VAULT_FOR_UFM, "vault") => vec!["[certificates] backend"],
            }
        );
    }

    /// Restores an environment variable's prior value when dropped.
    struct EnvironmentVariableGuard {
        name: &'static str,
        previous: Option<OsString>,
    }

    impl EnvironmentVariableGuard {
        /// Removes an environment variable and records its prior value.
        fn remove(name: &'static str) -> Self {
            let previous = std::env::var_os(name);
            if previous.is_some() {
                // SAFETY: callers mark tests `#[serial]` to avoid concurrent
                // reads or mutations of this process-wide state.
                unsafe {
                    std::env::remove_var(name);
                }
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvironmentVariableGuard {
        fn drop(&mut self) {
            if let Some(value) = &self.previous {
                // SAFETY: this restores the value `remove` cleared in a
                // `#[serial]` test, including while unwinding from a panic.
                unsafe {
                    std::env::set_var(self.name, value);
                }
            }
        }
    }

    // The zero acquire timeout fails the database step without touching the
    // network or starting database tasks. A missing shared Vault CA shows
    // which check ran first: a site that names no shared Vault gets past the
    // Vault settings it lacks, and `import_from = "vault"` fails on them before
    // the database could report a completed import. The CA lookup falls back to
    // `VAULT_CACERT`, so the test clears it; otherwise a shell with the other
    // `VAULT_*` variables set would build the client.
    #[tokio::test]
    #[serial]
    async fn startup_checks_shared_vault_settings_only_when_named() {
        use CredentialBackend::{Postgres, Vault};

        let _vault_cacert = EnvironmentVariableGuard::remove("VAULT_CACERT");
        let certificate_vault_ca =
            tempfile::NamedTempFile::new().expect("create the certificate vault CA file");
        let dedicated_vault = carbide_api_core::cfg::file::DedicatedVaultSettings {
            address: "https://certificate-vault.invalid:8200".to_string(),
            pki_mount_location: "pki".to_string(),
            pki_role_name: "machine".to_string(),
            token: Some("certificate-vault-token".to_string()),
            vault_cacert: Some(certificate_vault_ca.path().display().to_string()),
            namespace: None,
        };
        let missing_shared_vault = CredentialConfig {
            vault: VaultConfig {
                vault_cacert: Some("/nonexistent/vault-ca.crt".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let configured_shared_vault = CredentialConfig {
            vault: VaultConfig {
                address: Some(dedicated_vault.address.clone()),
                kv_mount_location: Some("secret".to_string()),
                pki_mount_location: Some(dedicated_vault.pki_mount_location.clone()),
                pki_role_name: Some(dedicated_vault.pki_role_name.clone()),
                token: dedicated_vault.token.clone(),
                vault_cacert: dedicated_vault.vault_cacert.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        for (scenario, secrets, certificates, credential_config, expected_error, expected_tasks) in [
            (
                "no setting names the shared vault",
                Some((vec![Postgres], Postgres, None)),
                DEDICATED_VAULT,
                &missing_shared_vault,
                "database_pool_acquire_timeout",
                1,
            ),
            (
                "import_from = vault is checked before the database",
                Some((vec![Postgres], Postgres, Some(ImportSource::Vault))),
                DEDICATED_VAULT,
                &missing_shared_vault,
                "vault connection settings are required by [secrets] import_from",
                0,
            ),
            (
                "shared vault used only for certificates has one refresh task",
                Some((vec![Postgres], Postgres, None)),
                (false, false, CertBackendKind::SharedVault),
                &configured_shared_vault,
                "database_pool_acquire_timeout",
                1,
            ),
            (
                "shared credentials and dedicated certificates have separate refresh tasks",
                Some((vec![Vault, Postgres], Postgres, None)),
                DEDICATED_VAULT,
                &configured_shared_vault,
                "database_pool_acquire_timeout",
                2,
            ),
        ] {
            let mut config = vault_selection_config(secrets, certificates);
            config.certificates.dedicated_vault = Some(dedicated_vault.clone());
            config.database_pool_acquire_timeout = std::time::Duration::ZERO;
            let mut join_set = JoinSet::new();
            let metrics =
                metrics_endpoint::new_metrics_setup("resource-validation-tests", "carbide", false)
                    .expect("test metrics setup");
            let error = setup_resources(
                &config,
                credential_config,
                &mut join_set,
                &CancellationToken::new(),
                &carbide_instrument::Instrumentation::from_meter_provider(&metrics.meter_provider),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{scenario}: startup must stop at its first failing check"));
            assert!(
                format!("{error:#}").contains(expected_error),
                "{scenario}: got {error:#}"
            );
            assert_eq!(join_set.len(), expected_tasks, "{scenario}: refresh tasks");
        }
    }

    #[test]
    fn config_credentials_file_overrides_environment_selected_file_source() {
        let mut carbide_config = carbide_api_core::test_support::default_config::get();
        carbide_config.credentials.ufm_source = UfmCredentialSource::Local;
        carbide_config.credentials.file =
            Some(carbide_api_core::cfg::file::CredentialFileSourceConfig {
                path: "/var/run/secrets/nico/ufm/credentials.yaml".into(),
                poll_interval: std::time::Duration::from_secs(17),
            });
        let credential_config = CredentialConfig {
            file: carbide_secrets::FileCredentialsConfig {
                enabled: Some(true),
                path: Some("legacy-credentials.yaml".into()),
                poll_interval: Some(std::time::Duration::from_secs(23)),
            },
            ..Default::default()
        };

        let file_config = file_credentials_config(&carbide_config, &credential_config);

        assert!(file_config.enabled());
        assert_eq!(
            file_config.path(),
            std::path::PathBuf::from("/var/run/secrets/nico/ufm/credentials.yaml")
        );
        assert_eq!(
            file_config.poll_interval(),
            std::time::Duration::from_secs(17)
        );
    }

    #[tokio::test]
    async fn ufm_source_controls_legacy_file_read_precedence() {
        let dir = tempfile::tempdir().expect("create credential directory");
        let path = dir.path().join("credentials.json");
        let key = CredentialKey::UfmAuth {
            fabric: "default".to_string(),
        };
        let local_credentials = Credentials::UsernamePassword {
            username: "local-user".to_string(),
            password: "local-token".to_string(),
        };
        let backend_credentials = Credentials::UsernamePassword {
            username: "legacy-user".to_string(),
            password: "legacy-token".to_string(),
        };

        enum Expected {
            Local,
            Backend,
            Blocked,
        }
        let default_ufm_source =
            carbide_api_core::cfg::file::CredentialsConfig::default().ufm_source;
        let cases = [
            (
                "default preserves a legacy file override",
                r#"{
  "ufm_auth_by_fabric": {
    "default": {
      "username": "local-user",
      "password": "local-token"
    }
  }
}"#,
                default_ufm_source,
                Expected::Local,
            ),
            (
                "default falls back when the legacy file has no entry",
                "{}",
                default_ufm_source,
                Expected::Backend,
            ),
            (
                "authoritative file entry",
                r#"{
  "ufm_auth_by_fabric": {
    "default": {
      "username": "local-user",
      "password": "local-token"
    }
  }
}"#,
                UfmCredentialSource::Local,
                Expected::Local,
            ),
            (
                "authoritative local source miss",
                "{}",
                UfmCredentialSource::Local,
                Expected::Blocked,
            ),
            (
                "backend mode ignores local entry",
                r#"{
  "ufm_auth_by_fabric": {
    "default": {
      "username": "local-user",
      "password": "local-token"
    }
  }
}"#,
                UfmCredentialSource::Backend,
                Expected::Backend,
            ),
        ];

        for (name, file_contents, ufm_source, expected) in cases {
            tokio::fs::write(&path, file_contents)
                .await
                .unwrap_or_else(|error| panic!("{name}: write local credential snapshot: {error}"));
            let mut carbide_config = carbide_api_core::test_support::default_config::get();
            let ib_config = carbide_config.ib_config.get_or_insert_default();
            ib_config.enabled = true;
            carbide_config.credentials.ufm_source = ufm_source;
            let credential_config = CredentialConfig {
                env: carbide_secrets::EnvCredentialsConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
                file: carbide_secrets::FileCredentialsConfig {
                    enabled: Some(true),
                    path: Some(path.clone()),
                    poll_interval: Some(std::time::Duration::from_secs(60)),
                },
                ..Default::default()
            };
            let mut readers = match local_credential_readers(
                &carbide_config,
                &credential_config,
                &carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            )
            .await
            {
                Ok(readers) => {
                    assert!(
                        !matches!(expected, Expected::Blocked),
                        "{name}: local-source startup unexpectedly succeeded"
                    );
                    readers
                }
                Err(error) => {
                    assert!(
                        matches!(expected, Expected::Blocked),
                        "{name}: build local readers: {error}"
                    );
                    assert!(
                        error.to_string().contains("default")
                            && error.to_string().contains("credentials.ufm_source"),
                        "{name}: {error}"
                    );
                    continue;
                }
            };
            let backend = MemoryCredentialStore::default();
            backend
                .set_credentials(&key, &backend_credentials)
                .await
                .expect("seed persistent backend");
            readers.push(Box::new(backend));
            let chain = carbide_secrets::ChainedCredentialReader::from(readers);

            let result = chain.get_credentials(&key).await;

            match expected {
                Expected::Local => assert_eq!(
                    result.unwrap_or_else(|error| panic!("{name}: file lookup failed: {error}")),
                    Some(local_credentials.clone()),
                    "{name}"
                ),
                Expected::Backend => assert_eq!(
                    result.unwrap_or_else(|error| panic!("{name}: backend lookup failed: {error}")),
                    Some(backend_credentials.clone()),
                    "{name}"
                ),
                Expected::Blocked => unreachable!("handled during startup validation"),
            }
        }
    }

    #[tokio::test]
    async fn local_ufm_validation_skips_disabled_ib_management() {
        let dir = tempfile::tempdir().expect("create credential directory");
        let path = dir.path().join("credentials.json");
        tokio::fs::write(&path, "{}")
            .await
            .expect("write empty credential snapshot");
        let mut carbide_config = carbide_api_core::test_support::default_config::get();
        carbide_config.ib_config = None;
        carbide_config.credentials.ufm_source = UfmCredentialSource::Local;
        carbide_config.credentials.file =
            Some(carbide_api_core::cfg::file::CredentialFileSourceConfig {
                path,
                poll_interval: std::time::Duration::from_secs(60),
            });
        let credential_config = CredentialConfig {
            env: carbide_secrets::EnvCredentialsConfig {
                enabled: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };

        local_credential_readers(
            &carbide_config,
            &credential_config,
            &carbide_instrument::Instrumentation::from_meter_provider(
                &opentelemetry::metrics::noop::NoopMeterProvider::new(),
            ),
        )
        .await
        .expect("disabled IB management must not require dormant UFM credentials");
    }

    /// Verifies local startup applies each explicit authentication mode to the highest-priority
    /// credential while preserving legacy empty-password selection.
    #[tokio::test]
    async fn local_ufm_validation_follows_explicit_auth_mode() {
        /// Describes one authentication policy, its ordered local passwords, and any startup error.
        #[derive(Debug)]
        struct Case {
            name: &'static str,
            auth: Option<UfmAuthMode>,
            passwords: &'static [&'static str],
            expected_error: Option<&'static str>,
        }

        const EMPTY_TOKEN_ERROR: &str = "UFM fabric \"default\" sets auth = \"token\", but its local UFM credential has an empty password";
        let cases = [
            // Explicit certificate mode must start without a local credential because it never reads one.
            Case {
                name: "client certificate",
                auth: Some(UfmAuthMode::ClientCertificate),
                passwords: &[],
                expected_error: None,
            },
            // Explicit token mode must retain the local credential prerequisite for its UFM token.
            Case {
                name: "token without credential",
                auth: Some(UfmAuthMode::Token),
                passwords: &[],
                expected_error: Some("credentials.ufm_source"),
            },
            // The first empty token entry must fail instead of falling through to a later valid entry.
            Case {
                name: "token with empty password",
                auth: Some(UfmAuthMode::Token),
                passwords: &["", "later-token"],
                expected_error: Some(EMPTY_TOKEN_ERROR),
            },
            // Whitespace-only input differs from exact empty input but is equally invalid as a token.
            Case {
                name: "token with whitespace-only password",
                auth: Some(UfmAuthMode::Token),
                passwords: &[" \t"],
                expected_error: Some(EMPTY_TOKEN_ERROR),
            },
            // A nonblank local password satisfies explicit token mode.
            Case {
                name: "token with nonblank password",
                auth: Some(UfmAuthMode::Token),
                passwords: &["token"],
                expected_error: None,
            },
            // Legacy selection still uses an empty password to select the SPIFFE certificate.
            Case {
                name: "legacy with empty password",
                auth: None,
                passwords: &[""],
                expected_error: None,
            },
        ];

        for case in cases {
            // Enable IB and apply the case's auth policy to the configured default fabric.
            let mut config = carbide_api_core::test_support::default_config::get();
            config.ib_config.get_or_insert_default().enabled = true;
            config
                .ib_fabrics
                .get_mut("default")
                .expect("default fabric")
                .auth = case.auth;

            // Build local readers in runtime priority order from the case's credential entries.
            let key = CredentialKey::UfmAuth {
                fabric: "default".to_string(),
            };
            let mut readers = Vec::<Box<dyn CredentialReader>>::new();
            for password in case.passwords {
                let reader = MemoryCredentialStore::default();
                reader
                    .set_credentials(&key, &Credentials::new("", *password))
                    .await
                    .unwrap_or_else(|error| panic!("{}: seed credential: {error}", case.name));
                readers.push(Box::new(reader));
            }

            let result = validate_local_ufm_credentials(&config, &readers).await;

            match case.expected_error {
                Some(expected) => {
                    let error = match result {
                        Ok(()) => panic!("{}: startup unexpectedly succeeded", case.name),
                        Err(error) => error,
                    };
                    assert!(
                        error.to_string().contains(expected),
                        "{}: {error}",
                        case.name
                    );
                }
                None => result.unwrap_or_else(|error| {
                    panic!("{}: startup unexpectedly failed: {error}", case.name)
                }),
            }
        }
    }

    #[tokio::test]
    async fn configured_ufm_source_controls_backend_mutations() {
        let key = CredentialKey::UfmAuth {
            fabric: "fabric-a".to_string(),
        };
        let credentials = Credentials::UsernamePassword {
            username: "ufm-user".to_string(),
            password: "ufm-token".to_string(),
        };
        let cases = [
            (
                "local ownership",
                UfmCredentialSource::Local,
                Some("local sources own all UFM credentials"),
            ),
            (
                "local-first compatibility ownership",
                UfmCredentialSource::LocalFirst,
                None,
            ),
            ("backend ownership", UfmCredentialSource::Backend, None),
        ];

        for (name, ufm_source, blocked_message) in cases {
            let mut carbide_config = carbide_api_core::test_support::default_config::get();
            carbide_config.credentials.ufm_source = ufm_source;
            let backend = Arc::new(MemoryCredentialStore::default());
            let writer =
                credential_writer_with_local_source_policies(&carbide_config, backend.clone());

            let result = writer.set_credentials(&key, &credentials).await;

            if let Some(blocked_message) = blocked_message {
                let error = result.expect_err("UFM backend mutation must be blocked");
                assert!(
                    matches!(
                        &error,
                        carbide_secrets::SecretsError::UfmCredentialMutationBlocked { .. }
                    ),
                    "{name}: {error}"
                );
                assert!(
                    error.to_string().contains(blocked_message),
                    "{name}: {error}"
                );
                assert_eq!(
                    backend
                        .get_credentials_from_writer(&key)
                        .await
                        .unwrap_or_else(|error| panic!("{name}: read backend: {error}")),
                    None,
                    "{name}"
                );
            } else {
                result.unwrap_or_else(|error| panic!("{name}: write backend: {error}"));
                assert_eq!(
                    backend
                        .get_credentials_from_writer(&key)
                        .await
                        .unwrap_or_else(|error| panic!("{name}: read backend: {error}")),
                    Some(credentials.clone()),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn bmc_site_wide_root_source_controls_v0_read_precedence() {
        enum Expected {
            Local,
            Backend,
            Blocked,
        }

        let dir = tempfile::tempdir().expect("create credential directory");
        let path = dir.path().join("credentials.json");
        let key = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        };
        let local_credentials = Credentials::new("root", "local-password");
        let backend_credentials = Credentials::new("root", "backend-password");
        let cases = [
            (
                "local-first preserves the file override",
                r#"{"bmc_site_wide_root":{"username":"root","password":"local-password"}}"#,
                BmcSiteWideRootSource::LocalFirst,
                Expected::Local,
            ),
            (
                "local-first preserves backend fallback for upgrades",
                "{}",
                BmcSiteWideRootSource::LocalFirst,
                Expected::Backend,
            ),
            (
                "local ownership does not gate reader construction",
                "{}",
                BmcSiteWideRootSource::Local,
                Expected::Blocked,
            ),
            (
                "local ownership overrides an existing backend value",
                r#"{"bmc_site_wide_root":{"username":"root","password":"local-password"}}"#,
                BmcSiteWideRootSource::Local,
                Expected::Local,
            ),
            (
                "backend ownership ignores the file entry",
                r#"{"bmc_site_wide_root":{"username":"root","password":"local-password"}}"#,
                BmcSiteWideRootSource::Backend,
                Expected::Backend,
            ),
        ];

        for (name, file_contents, source, expected) in cases {
            tokio::fs::write(&path, file_contents)
                .await
                .unwrap_or_else(|error| panic!("{name}: write credential file: {error}"));
            let mut carbide_config = carbide_api_core::test_support::default_config::get();
            carbide_config.credentials.bmc_site_wide_root_source = source;
            let credential_config = CredentialConfig {
                env: carbide_secrets::EnvCredentialsConfig {
                    enabled: Some(false),
                    ..Default::default()
                },
                file: carbide_secrets::FileCredentialsConfig {
                    enabled: Some(true),
                    path: Some(path.clone()),
                    poll_interval: Some(std::time::Duration::from_secs(60)),
                },
                ..Default::default()
            };
            let mut readers = local_credential_readers(
                &carbide_config,
                &credential_config,
                &carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: construct readers: {error}"));
            let backend = MemoryCredentialStore::default();
            backend
                .set_credentials(&key, &backend_credentials)
                .await
                .expect("seed backend");
            readers.push(Box::new(backend));
            let chain = carbide_secrets::ChainedCredentialReader::from(readers);

            match expected {
                Expected::Local => assert_eq!(
                    chain.get_credentials(&key).await.expect("read local v0"),
                    Some(local_credentials.clone()),
                    "{name}"
                ),
                Expected::Backend => assert_eq!(
                    chain.get_credentials(&key).await.expect("read backend v0"),
                    Some(backend_credentials.clone()),
                    "{name}"
                ),
                Expected::Blocked => assert!(matches!(
                    chain.get_credentials(&key).await,
                    Err(SecretsError::BmcSiteWideRootV0CredentialReadBlocked)
                )),
            }
        }
    }

    #[tokio::test]
    async fn configured_bmc_site_wide_root_source_controls_only_v0_mutations() {
        let v0 = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        };
        let v1 = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRootVersioned { version: 1 },
        };
        let credentials = Credentials::new("root", "password");
        let mut carbide_config = carbide_api_core::test_support::default_config::get();
        carbide_config.credentials.bmc_site_wide_root_source = BmcSiteWideRootSource::Local;
        let backend = Arc::new(MemoryCredentialStore::default());
        let writer = credential_writer_with_local_source_policies(&carbide_config, backend.clone());

        assert!(matches!(
            writer.set_credentials(&v0, &credentials).await,
            Err(SecretsError::BmcSiteWideRootV0CredentialMutationBlocked)
        ));
        writer
            .set_credentials(&v1, &credentials)
            .await
            .expect("versioned root mutation must remain enabled");
        assert_eq!(
            backend
                .get_credentials_from_writer(&v1)
                .await
                .expect("read versioned backend credential"),
            Some(credentials)
        );
    }

    /// The pool builder rejects zero-valued lifecycle settings before it
    /// touches the database, naming the offending field.
    #[tokio::test]
    async fn zero_database_pool_durations_are_rejected_at_startup() {
        type ZeroOut = fn(&mut CarbideConfig);
        let cases: [(&str, ZeroOut); 3] = [
            ("database_pool_acquire_timeout", |config| {
                config.database_pool_acquire_timeout = std::time::Duration::ZERO
            }),
            ("database_pool_idle_timeout", |config| {
                config.database_pool_idle_timeout = std::time::Duration::ZERO
            }),
            ("database_pool_max_lifetime", |config| {
                config.database_pool_max_lifetime = std::time::Duration::ZERO
            }),
        ];
        for (field, zero_out) in cases {
            let mut config = carbide_api_core::test_support::default_config::get();
            zero_out(&mut config);
            let error = connect_postgres(&config)
                .await
                .expect_err("a zero-valued pool duration must be rejected");
            assert!(
                error.to_string().contains(field),
                "error must name `{field}`, got: {error}"
            );
        }
    }

    fn unreachable_connect_options() -> sqlx::postgres::PgConnectOptions {
        // Nothing listens on this port on localhost, so the connection is
        // refused immediately instead of hanging on a real timeout.
        "postgres://user:pass@127.0.0.1:1/db"
            .parse()
            .expect("valid connection string")
    }

    fn bounded_pool_options() -> sqlx::pool::PoolOptions<sqlx::Postgres> {
        // Some environments don't refuse a closed low port immediately (e.g.
        // a firewall drops the SYN instead of sending RST), so each attempt
        // is bounded explicitly rather than relying on the OS to fail fast.
        sqlx::pool::PoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_millis(200))
    }

    /// A `retry_timeout` of zero preserves the old behavior: fail on the
    /// very first connection attempt, no retry, and the error doesn't
    /// falsely claim it retried.
    #[tokio::test]
    async fn connect_with_retry_fails_immediately_when_timeout_is_zero() {
        let start = std::time::Instant::now();
        let error = connect_with_retry(
            bounded_pool_options(),
            unreachable_connect_options(),
            std::time::Duration::ZERO,
        )
        .await
        .expect_err("an unreachable database must fail");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "a zero retry timeout must not wait between attempts"
        );
        assert!(
            !error.to_string().contains("retrying"),
            "a single, unretried attempt must not claim it retried, got: {error}"
        );
    }

    /// With a non-zero `retry_timeout`, a still-unreachable database keeps
    /// getting retried until the window elapses, then fails -- it does not
    /// give up on the first error, and it does not retry forever.
    #[tokio::test]
    async fn connect_with_retry_retries_until_timeout_then_fails() {
        let retry_timeout = std::time::Duration::from_millis(1500);
        let start = std::time::Instant::now();
        let error = connect_with_retry(
            bounded_pool_options(),
            unreachable_connect_options(),
            retry_timeout,
        )
        .await
        .expect_err("a database that never becomes reachable must eventually fail");
        assert!(
            start.elapsed() >= retry_timeout,
            "must keep retrying for the full window before giving up"
        );
        assert!(
            error.to_string().contains("retrying for"),
            "error should explain it gave up after retrying, got: {error}"
        );
    }

    /// A hostname that can never resolve (DNS failure, not just a refused
    /// TCP connection) is retried like any other connection error, and a
    /// lookup that hangs can't run a single attempt past the remaining
    /// window: total time stays close to `retry_timeout` either way.
    #[tokio::test]
    async fn connect_with_retry_bounds_a_dns_resolution_failure() {
        // ".invalid" is reserved by RFC 2606 to never resolve.
        let connect_options = "postgres://user:pass@nowhere.invalid/db"
            .parse::<sqlx::postgres::PgConnectOptions>()
            .expect("valid connection string");
        let retry_timeout = std::time::Duration::from_millis(1500);
        let start = std::time::Instant::now();
        let error = connect_with_retry(bounded_pool_options(), connect_options, retry_timeout)
            .await
            .expect_err("a hostname that never resolves must eventually fail");
        assert!(
            start.elapsed() >= retry_timeout
                && start.elapsed() < retry_timeout + std::time::Duration::from_secs(2),
            "must give up close to the retry window even if DNS resolution hangs, took {:?}",
            start.elapsed()
        );
        assert!(error.to_string().contains("retrying for"));
    }

    /// Once the retry window has fully elapsed, the loop gives up right
    /// away instead of sleeping for a full backoff delay and trying again --
    /// a `retry_timeout` shorter than the first backoff delay means the
    /// window is already gone by the time the loop would otherwise retry.
    #[tokio::test]
    async fn connect_with_retry_does_not_retry_once_the_window_is_already_gone() {
        let retry_timeout = std::time::Duration::from_millis(50);
        let start = std::time::Instant::now();
        let result = connect_with_retry(
            bounded_pool_options(),
            unreachable_connect_options(),
            retry_timeout,
        )
        .await;
        assert!(result.is_err(), "an unreachable database must fail");
        assert!(
            start.elapsed() < std::time::Duration::from_millis(500),
            "must give up as soon as the window closes rather than sleeping for a full \
             backoff delay first, took {:?}",
            start.elapsed()
        );
    }
}
