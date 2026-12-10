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

//! Handler for SwitchControllerState::Configuring.

use carbide_secrets::credentials::{CredentialKey, Credentials};
use carbide_uuid::switch::SwitchId;
use chrono::{DateTime, Utc};
use model::switch::{
    ConfigureCertificateState, ConfiguringState, DisableMtlsState, Switch, SwitchControllerState,
};
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::certificate::{
    ConfigureSwitchCertificateMode, DisableSwitchMtlsPollOutcome,
    StartConfigureSwitchCertificateResult, StartDisableSwitchMtlsResult,
    poll_configure_switch_certificate_job, poll_disable_switch_mtls_job,
    start_configure_switch_certificate, start_disable_switch_mtls,
};
use crate::context::SwitchStateHandlerContextObjects;
use crate::nvos_password_rotation::{
    NvosPasswordRotationOutcome, expected_nvos_credential_pair, read_nvos_site_credentials,
    reconcile_nvos_password_rotation,
};

/// Result of resolving the current per-switch NVOS credential.
pub(crate) enum NvosAdminCredentialStatus {
    /// A credential is available to resolve the component-manager endpoint.
    Available,

    /// No credential source exists, so credential-dependent work is not actionable yet.
    Skip,

    /// Credential state required to resolve a usable credential is inconsistent.
    Error(String),
}

/// Handles the Configuring state for a switch.
pub async fn handle_configuring(
    switch_id: &SwitchId,
    state: &mut Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    let config_state = match &state.controller_state.value {
        SwitchControllerState::Configuring { config_state } => config_state.clone(),
        _ => unreachable!("handle_configuring called with non-Configuring state"),
    };

    match config_state {
        ConfiguringState::DisableMtls { disable_mtls } => {
            handle_disable_mtls(switch_id, state, ctx, disable_mtls).await
        }
        ConfiguringState::ConfigureCertificate {
            configure_certificate,
            retry_count,
            retry_at,
            mtls_removed,
            unknown_since,
        } => {
            let progress = CertificateProgress {
                retry_count,
                retry_at,
                mtls_removed,
                unknown_since,
            };
            handle_configure_certificate(switch_id, state, ctx, configure_certificate, progress)
                .await
        }
        ConfiguringState::RotateOsPassword => {
            handle_rotate_os_password(switch_id, state, ctx).await
        }
    }
}

async fn handle_rotate_os_password(
    switch_id: &SwitchId,
    state: &mut Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    match reconcile_nvos_password_rotation(switch_id, state, ctx).await? {
        NvosPasswordRotationOutcome::UpToDate => Ok(StateHandlerOutcome::transition(
            SwitchControllerState::FetchInfo,
        )),
        NvosPasswordRotationOutcome::Waiting(reason) => Ok(StateHandlerOutcome::wait(reason)),
        NvosPasswordRotationOutcome::CredentialError(cause) => Ok(StateHandlerOutcome::transition(
            SwitchControllerState::Error {
                cause,
                resume_bring_up: false,
            },
        )),
    }
}

/// Persists and verifies the effective per-switch NVOS credential.
pub(crate) async fn persist_nvos_admin_credentials(
    switch_id: &SwitchId,
    bmc_mac_address: mac_address::MacAddress,
    credentials: &Credentials,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<(), StateHandlerError> {
    let key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

    ctx.services
        .credential_manager
        .set_credentials(&key, credentials)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "switch {switch_id}: failed to persist NVOS credentials: {error}"
            ))
        })?;

    let persisted = ctx
        .services
        .credential_manager
        .get_credentials_from_writer(&key)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "switch {switch_id}: failed to read back NVOS credentials: {error}"
            ))
        })?;

    if persisted.as_ref() != Some(credentials) {
        return Err(StateHandlerError::GenericError(eyre::eyre!(
            "switch {switch_id}: NVOS credential writer readback did not match"
        )));
    }

    let effective = ctx
        .services
        .credential_manager
        .get_credentials(&key)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "switch {switch_id}: failed to read effective NVOS credentials: {error}"
            ))
        })?;

    if effective.as_ref() != Some(credentials) {
        return Err(StateHandlerError::GenericError(eyre::eyre!(
            "switch {switch_id}: NVOS credential is shadowed in the effective read chain"
        )));
    }

    Ok(())
}

/// Ensures the credential manager contains the switch's current NVOS credential.
///
/// Expected-switch credentials seed the initial value before rotation starts.
/// While the initial rotation is staged, the captured per-switch credential is
/// preserved. After convergence, it is repaired from the immutable confirmed
/// site credential.
pub(crate) async fn ensure_nvos_admin_credentials(
    switch_id: &SwitchId,
    bmc_mac_address: mac_address::MacAddress,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<NvosAdminCredentialStatus, StateHandlerError> {
    let key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

    // This effective value may be the bootstrap credential, the confirmed
    // credential, or a target persisted immediately before DB promotion.
    let existing = ctx
        .services
        .credential_manager
        .get_credentials(&key)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "switch {switch_id}: failed to read NVOS credentials from credential store: {error}"
            ))
        })?;

    let expected_switch =
        db::expected_switch::find_by_bmc_mac_address(&ctx.services.db_pool, bmc_mac_address)
            .await?;

    let operation = db::credential_rotation::device_rotation_operation_state(
        &ctx.services.db_pool,
        db::credential_rotation::CredentialRotationType::Nvos,
        bmc_mac_address,
    )
    .await?;

    // Rotation may resume after a restart. Before initial confirmation, retain
    // any valid per-switch credential. Also retain a staged target that was
    // persisted before its matching DB promotion completed.
    if let Some(operation) = operation.as_ref()
        && let Some(staged_version) = operation.rotating_to_version
    {
        let existing_password = match existing.as_ref() {
            Some(Credentials::UsernamePassword { username, password })
                if !username.is_empty() && !password.is_empty() =>
            {
                Some(password.as_str())
            }
            _ => None,
        };

        if operation.current_version.is_none() {
            // During initial rotation, no versioned credential is confirmed.
            // Preserve any valid per-switch credential so retries keep a
            // usable password.
            return Ok(if existing_password.is_some() {
                NvosAdminCredentialStatus::Available
            } else {
                NvosAdminCredentialStatus::Error(
                    "Staged NVOS rotation has no valid current per-switch credential".to_string(),
                )
            });
        }

        if let Some(existing_password) = existing_password
            && let Some(Credentials::UsernamePassword {
                password: staged_password,
                ..
            }) = read_nvos_site_credentials(
                switch_id,
                staged_version,
                ctx.services.credential_manager.as_ref(),
            )
            .await?
            && existing_password == staged_password
        {
            // Completion persists the target before promoting its DB version.
            // Preserve that target when recovering between those two steps.
            return Ok(NvosAdminCredentialStatus::Available);
        }
    }

    // Expected-switch data provides bootstrap credentials and the fallback
    // username because site-wide rotation targets contain only a password.
    let Some(expected_switch) = expected_switch else {
        return Ok(NvosAdminCredentialStatus::Error(format!(
            "No expected switch found for BMC MAC {bmc_mac_address}"
        )));
    };

    let expected_credentials = match expected_nvos_credential_pair(
        expected_switch.nvos_username.as_deref(),
        expected_switch.nvos_password.as_deref(),
    ) {
        Ok(None) => None,
        Ok(Some(credentials)) => Some(credentials),
        Err(error) => return Ok(NvosAdminCredentialStatus::Error(error.to_string())),
    };

    let current_version = operation
        .as_ref()
        .and_then(|operation| operation.current_version);

    let (credentials, source) = match current_version {
        Some(current_version) => {
            // A confirmed version is authoritative. Repair its password from
            // the immutable site credential instead of stale bootstrap data.
            let versioned = read_nvos_site_credentials(
                switch_id,
                current_version,
                ctx.services.credential_manager.as_ref(),
            )
            .await?
            .ok_or_else(|| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "switch {switch_id}: confirmed NVOS credential version {current_version} \
                     is missing"
                ))
            })?;

            let Credentials::UsernamePassword { password, .. } = versioned;

            if password.is_empty() {
                return Ok(NvosAdminCredentialStatus::Error(format!(
                    "Confirmed NVOS credential version {current_version} has an empty password"
                )));
            }

            // Rotation changes only the password. Preserve the established
            // per-switch username, or recover it from expected-switch data.
            let username = match existing.as_ref() {
                Some(Credentials::UsernamePassword { username, .. }) if !username.is_empty() => {
                    username.clone()
                }
                _ => {
                    let Some((username, _)) = expected_credentials else {
                        return Ok(NvosAdminCredentialStatus::Error(format!(
                            "Cannot restore confirmed NVOS credential version {current_version} \
                             without an expected-switch username"
                        )));
                    };

                    username.to_string()
                }
            };

            let credentials = Credentials::UsernamePassword { username, password };
            (credentials, "confirmed rotation version")
        }
        None => {
            // Before first convergence, expected-switch credentials bootstrap
            // the per-switch key.
            let Some((username, password)) = expected_credentials else {
                // Preserve an existing credential when bootstrap input is
                // absent so rotation can use it as the current credential.
                let Some(credentials) = existing else {
                    tracing::info!(
                        switch_id = ?switch_id,
                        bmc_mac_address = %bmc_mac_address,
                        "Switch: no NVOS credentials in credential store or expected switch; skipping",
                    );

                    return Ok(NvosAdminCredentialStatus::Skip);
                };

                persist_nvos_admin_credentials(switch_id, bmc_mac_address, &credentials, ctx)
                    .await?;

                return Ok(NvosAdminCredentialStatus::Available);
            };

            (
                Credentials::UsernamePassword {
                    username: username.to_string(),
                    password: password.to_string(),
                },
                "expected switch",
            )
        }
    };

    // Availability is reported only after writer and effective readback agree.
    persist_nvos_admin_credentials(switch_id, bmc_mac_address, &credentials, ctx).await?;

    tracing::info!(
        switch_id = ?switch_id,
        bmc_mac_address = %bmc_mac_address,
        source,
        "Switch: restored NVOS admin credentials",
    );

    Ok(NvosAdminCredentialStatus::Available)
}

async fn handle_disable_mtls(
    switch_id: &SwitchId,
    state: &Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
    disable_mtls: DisableMtlsState,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    match disable_mtls {
        DisableMtlsState::Start => handle_disable_mtls_start(switch_id, state, ctx).await,
        DisableMtlsState::WaitForComplete { job_id } => {
            handle_disable_mtls_wait_for_complete(switch_id, ctx, &job_id).await
        }
    }
}

/// Failed certificate attempts after which the switch goes to `Error`.
const MAX_CERTIFICATE_ATTEMPTS: u32 = 10;

/// How long an unreadable certificate job status is tolerated before `Error`.
const CERTIFICATE_STATUS_UNKNOWN_TIMEOUT: chrono::Duration = chrono::Duration::minutes(10);

/// How long NVOS may stay unreachable before a certificate install is abandoned.
const NVOS_UNREACHABLE_TIMEOUT: chrono::Duration = chrono::Duration::minutes(15);

/// Pause after a failed install before resubmitting.
const CERTIFICATE_RETRY_DELAY: chrono::Duration = chrono::Duration::seconds(30);

fn configure_certificate_state(
    configure_certificate: ConfigureCertificateState,
    retry_count: u32,
    mtls_removed: bool,
) -> SwitchControllerState {
    SwitchControllerState::Configuring {
        config_state: ConfiguringState::ConfigureCertificate {
            configure_certificate,
            retry_count,
            retry_at: None,
            mtls_removed,
            unknown_since: None,
        },
    }
}

/// Persisted `ConfigureCertificate` bookkeeping besides the sub-state.
struct CertificateProgress {
    retry_count: u32,
    retry_at: Option<DateTime<Utc>>,
    mtls_removed: bool,
    unknown_since: Option<DateTime<Utc>>,
}

fn certificate_wait_state(
    job_id: &str,
    retry_count: u32,
    mtls_removed: bool,
    unknown_since: Option<DateTime<Utc>>,
) -> SwitchControllerState {
    SwitchControllerState::Configuring {
        config_state: ConfiguringState::ConfigureCertificate {
            configure_certificate: ConfigureCertificateState::WaitForComplete {
                job_id: job_id.to_string(),
            },
            retry_count,
            retry_at: None,
            mtls_removed,
            unknown_since,
        },
    }
}

/// Where initial ingestion continues once mTLS removal is done or skipped.
/// Persist that bindings were removed before the first install attempt.
pub(crate) fn configure_certificate_start(mtls_removed: bool) -> SwitchControllerState {
    configure_certificate_state(ConfigureCertificateState::Start, 0, mtls_removed)
}

async fn handle_disable_mtls_start(
    switch_id: &SwitchId,
    state: &Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    if let Some(outcome) = ensure_certificate_operation_credentials(switch_id, state, ctx).await? {
        return Ok(outcome);
    }

    match start_disable_switch_mtls(switch_id, state, ctx).await? {
        StartDisableSwitchMtlsResult::Skipped => Ok(StateHandlerOutcome::transition(
            configure_certificate_start(false),
        )),
        StartDisableSwitchMtlsResult::EarlyTransition(outcome) => Ok(outcome),
        StartDisableSwitchMtlsResult::JobStarted(job_id) => Ok(StateHandlerOutcome::transition(
            SwitchControllerState::Configuring {
                config_state: ConfiguringState::DisableMtls {
                    disable_mtls: DisableMtlsState::WaitForComplete { job_id },
                },
            },
        )),
    }
}

async fn handle_disable_mtls_wait_for_complete(
    switch_id: &SwitchId,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
    job_id: &str,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    match poll_disable_switch_mtls_job(switch_id, ctx, job_id).await? {
        DisableSwitchMtlsPollOutcome::Completed => {
            tracing::info!(
                %job_id,
                switch_id = ?switch_id,
                "Switch: existing mTLS bindings disabled",
            );
            Ok(StateHandlerOutcome::transition(
                configure_certificate_start(true),
            ))
        }
        // Certificate configuration is deliberately not attempted: it would
        // reach NVUE through the same stale client trust.
        DisableSwitchMtlsPollOutcome::Failed(cause) => Ok(StateHandlerOutcome::transition(
            SwitchControllerState::Error {
                cause: format!(
                    "Switch {switch_id}: disabling existing mTLS bindings failed; \
                     certificate configuration was not attempted: {cause}"
                ),
                resume_bring_up: false,
            },
        )),
        DisableSwitchMtlsPollOutcome::InProgress => Ok(StateHandlerOutcome::wait(format!(
            "switch mTLS-disable job {job_id} in progress"
        ))),
    }
}

async fn handle_configure_certificate(
    switch_id: &SwitchId,
    state: &mut Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
    configure_certificate: ConfigureCertificateState,
    progress: CertificateProgress,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    let CertificateProgress {
        retry_count,
        retry_at,
        mtls_removed,
        unknown_since,
    } = progress;
    match configure_certificate {
        ConfigureCertificateState::Start => {
            if let Some(retry_at) = retry_at.filter(|retry_at| Utc::now() < *retry_at) {
                return Ok(StateHandlerOutcome::wait(format!(
                    "retrying certificate configuration after {retry_at}"
                )));
            }
            handle_configure_certificate_start(
                switch_id,
                state,
                ctx,
                CertificateProgress {
                    retry_count,
                    retry_at,
                    mtls_removed,
                    unknown_since,
                },
            )
            .await
        }
        ConfigureCertificateState::WaitForComplete { job_id } => {
            handle_configure_certificate_wait_for_complete(
                switch_id,
                ctx,
                &job_id,
                retry_count,
                mtls_removed,
                unknown_since,
            )
            .await
        }
    }
}

/// Ensures the per-switch NVOS credential that component-manager endpoints need.
///
/// Returns `Some(wait)` when the operation must wait for credentials to be
/// imported or corrected, and `None` when it may proceed.
async fn ensure_certificate_operation_credentials(
    switch_id: &SwitchId,
    state: &Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
) -> Result<Option<StateHandlerOutcome<SwitchControllerState>>, StateHandlerError> {
    // Disabling mTLS and configuring certificates skip without either a rack
    // association or component manager. Resolve credentials only when those
    // operations can start so skipped configurations retain their existing
    // behavior.
    //
    // Certificate endpoint construction requires a per-switch NVOS
    // username/password. Preserve an existing effective credential. When it is
    // absent, use the rotation resolver to seed expected-switch bootstrap data.
    if state.rack_id.is_some()
        && ctx.services.component_manager.is_some()
        && let Some(bmc_mac_address) = state.bmc_mac_address
    {
        let key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

        let credential_exists = ctx
            .services
            .credential_manager
            .get_credentials(&key)
            .await
            .map_err(|error| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "switch {switch_id}: failed to read NVOS credentials from credential store: {error}"
                ))
            })?
            .is_some();

        if !credential_exists {
            match ensure_nvos_admin_credentials(switch_id, bmc_mac_address, ctx).await? {
                NvosAdminCredentialStatus::Available => {}
                NvosAdminCredentialStatus::Skip => {
                    // Stay in the current `Start` state so periodic
                    // reconciliation retries after credentials are imported.
                    return Ok(Some(StateHandlerOutcome::wait(format!(
                        "switch {switch_id}: waiting for NVOS admin credentials"
                    ))));
                }
                NvosAdminCredentialStatus::Error(cause) => {
                    // Expected-switch credential metadata can be corrected
                    // without resetting the switch controller state.
                    return Ok(Some(StateHandlerOutcome::wait(format!(
                        "switch {switch_id}: waiting for valid NVOS admin credentials: {cause}"
                    ))));
                }
            }
        }
    }

    Ok(None)
}

async fn handle_configure_certificate_start(
    switch_id: &SwitchId,
    state: &Switch,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
    progress: CertificateProgress,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    let CertificateProgress {
        retry_count,
        mtls_removed,
        unknown_since: unreachable_since,
        ..
    } = progress;
    if let Some(outcome) = ensure_certificate_operation_credentials(switch_id, state, ctx).await? {
        return Ok(outcome);
    }

    match start_configure_switch_certificate(
        switch_id,
        state,
        ctx,
        None,
        // Once bindings are removed or a job was submitted, restoration is
        // mandatory and must not be skipped.
        if mtls_removed || retry_count > 0 {
            ConfigureSwitchCertificateMode::BringUpRetry
        } else {
            ConfigureSwitchCertificateMode::BringUp
        },
    )
    .await?
    {
        StartConfigureSwitchCertificateResult::EarlyTransition(outcome) => Ok(outcome),
        // Give up visibly rather than wait forever.
        StartConfigureSwitchCertificateResult::NvosUnreachable(reason) => {
            let Some(since) = unreachable_since else {
                return Ok(StateHandlerOutcome::transition(
                    SwitchControllerState::Configuring {
                        config_state: ConfiguringState::ConfigureCertificate {
                            configure_certificate: ConfigureCertificateState::Start,
                            retry_count,
                            retry_at: None,
                            mtls_removed,
                            unknown_since: Some(Utc::now()),
                        },
                    },
                ));
            };
            if Utc::now() - since >= NVOS_UNREACHABLE_TIMEOUT {
                let consequence = if mtls_removed || retry_count > 0 {
                    "mTLS restoration is incomplete"
                } else {
                    "certificate configuration not completed"
                };
                return Ok(StateHandlerOutcome::transition(
                    SwitchControllerState::Error {
                        cause: format!(
                            "Switch {switch_id}: NVOS unreachable since {since}; \
                             {consequence}: {reason}"
                        ),
                        resume_bring_up: true,
                    },
                ));
            }
            Ok(StateHandlerOutcome::wait(format!(
                "waiting for NVOS to be reachable: {reason}"
            )))
        }
        // NVOS answered, so the outage ended even though submission failed.
        // Clear the timer, count the attempt and back off; the budget bounds
        // repeated rejections.
        StartConfigureSwitchCertificateResult::SubmissionFailed(error) => {
            let attempts = retry_count + 1;
            if attempts >= MAX_CERTIFICATE_ATTEMPTS {
                let consequence = if mtls_removed {
                    "mTLS restoration is incomplete"
                } else {
                    "certificate configuration not completed"
                };
                return Ok(StateHandlerOutcome::transition(
                    SwitchControllerState::Error {
                        cause: format!(
                            "Switch {switch_id}: certificate submission failed after \
                             {attempts} attempts; {consequence}: {error}"
                        ),
                        resume_bring_up: true,
                    },
                ));
            }
            tracing::warn!(%switch_id, attempts, %error, "Switch: certificate submission failed; retrying");
            Ok(StateHandlerOutcome::transition(
                SwitchControllerState::Configuring {
                    config_state: ConfiguringState::ConfigureCertificate {
                        configure_certificate: ConfigureCertificateState::Start,
                        retry_count: attempts,
                        retry_at: Some(Utc::now() + CERTIFICATE_RETRY_DELAY),
                        mtls_removed,
                        unknown_since: None,
                    },
                },
            ))
        }
        StartConfigureSwitchCertificateResult::JobStarted(job_id) => Ok(
            StateHandlerOutcome::transition(configure_certificate_state(
                ConfigureCertificateState::WaitForComplete { job_id },
                retry_count,
                mtls_removed,
            )),
        ),
    }
}

async fn handle_configure_certificate_wait_for_complete(
    switch_id: &SwitchId,
    ctx: &mut StateHandlerContext<'_, SwitchStateHandlerContextObjects>,
    job_id: &str,
    retry_count: u32,
    mtls_removed: bool,
    unknown_since: Option<DateTime<Utc>>,
) -> Result<StateHandlerOutcome<SwitchControllerState>, StateHandlerError> {
    // A failed lookup is an unreadable status, not a reason to drop the job:
    // let it reach the timeout instead of retrying the error indefinitely.
    let outcome = match poll_configure_switch_certificate_job(switch_id, ctx, job_id).await {
        Ok(outcome) => outcome,
        Err(StateHandlerError::GenericError(error)) => {
            crate::certificate::ConfigureSwitchCertificatePollOutcome::Unknown(error.to_string())
        }
        Err(error) => return Err(error),
    };
    match outcome {
        crate::certificate::ConfigureSwitchCertificatePollOutcome::Completed => {
            tracing::info!(
                %job_id,
                switch_id = ?switch_id,
                "Switch: switch certificate configuration completed",
            );
            Ok(StateHandlerOutcome::transition(
                SwitchControllerState::Configuring {
                    config_state: ConfiguringState::RotateOsPassword,
                },
            ))
        }
        // Initial ingestion has removed mTLS bindings by this point, so a failed
        // install leaves the switch without the required mTLS. NVOS may still be
        // booting, so resubmit until the attempt budget is spent.
        crate::certificate::ConfigureSwitchCertificatePollOutcome::Failed(cause) => {
            let attempts = retry_count + 1;
            if attempts >= MAX_CERTIFICATE_ATTEMPTS {
                return Ok(StateHandlerOutcome::transition(
                    SwitchControllerState::Error {
                        cause: format!(
                            "Switch {switch_id}: certificate configuration failed after \
                             {attempts} attempts; mTLS restoration is incomplete: {cause}"
                        ),
                        resume_bring_up: true,
                    },
                ));
            }
            tracing::warn!(
                %job_id,
                switch_id = ?switch_id,
                attempts,
                %cause,
                "Switch: certificate configuration failed; retrying",
            );
            Ok(StateHandlerOutcome::transition(
                SwitchControllerState::Configuring {
                    config_state: ConfiguringState::ConfigureCertificate {
                        configure_certificate: ConfigureCertificateState::Start,
                        retry_count: attempts,
                        retry_at: Some(Utc::now() + CERTIFICATE_RETRY_DELAY),
                        mtls_removed: true,
                        unknown_since: None,
                    },
                },
            ))
        }
        // The job may still be running, so keep its ID rather than resubmit.
        // A job that stays unreadable (e.g. RMS lost it) ends in `Error`;
        // a ReconfigureCertificate maintenance request recovers from there.
        crate::certificate::ConfigureSwitchCertificatePollOutcome::Unknown(cause) => {
            tracing::warn!(%job_id, %switch_id, %cause, "Switch: certificate job status unknown");
            let Some(since) = unknown_since else {
                return Ok(StateHandlerOutcome::transition(certificate_wait_state(
                    job_id,
                    retry_count,
                    mtls_removed,
                    Some(Utc::now()),
                )));
            };
            if Utc::now() - since >= CERTIFICATE_STATUS_UNKNOWN_TIMEOUT {
                return Ok(StateHandlerOutcome::transition(
                    SwitchControllerState::Error {
                        cause: format!(
                            "Switch {switch_id}: status of certificate job {job_id} unavailable \
                             since {since}; mTLS restoration may be incomplete: {cause}"
                        ),
                        resume_bring_up: true,
                    },
                ));
            }
            Ok(StateHandlerOutcome::wait(format!(
                "switch certificate job {job_id} status unknown: {cause}"
            )))
        }
        crate::certificate::ConfigureSwitchCertificatePollOutcome::InProgress => {
            if unknown_since.is_some() {
                // Status is readable again; reset the unknown-status clock.
                return Ok(StateHandlerOutcome::transition(certificate_wait_state(
                    job_id,
                    retry_count,
                    mtls_removed,
                    None,
                )));
            }
            Ok(StateHandlerOutcome::wait(format!(
                "switch certificate job {job_id} in progress"
            )))
        }
    }
}
