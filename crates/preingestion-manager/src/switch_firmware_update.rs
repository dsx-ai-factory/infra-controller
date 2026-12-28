// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Switch firmware and NVOS updates, started by the firmware check after TLS
//! setup and finished before ingestion.
//!
//! The phases follow switch reprovisioning: the rack profile's firmware object,
//! then the NVOS system image, then recovery of the desired NVOS password. Each
//! phase uses the rack-level RMS manager that rack maintenance submits through,
//! with the switch's BMC MAC as its RMS node ID until the switch exists.

use std::fmt;
use std::net::IpAddr;

use carbide_secrets::credentials::{CredentialKey, Credentials};
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::{SwitchEndpoint, SwitchPasswordRotationState};
use component_manager::switch_endpoint::resolve_pre_ingestion_switch_endpoints;
use component_manager::{NvosUpdateRequest, RackFirmwareUpdateRequest};
use db::expected_switch::PreIngestionSwitchRmsIdentity;
use mac_address::MacAddress;
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeDeviceInfo, FirmwareUpgradeDeviceStatus,
    FirmwareUpgradeJob, NvosUpdateJob, NvosUpdateSwitchStatus,
};
use model::rack_type::RackProfile;
use model::site_explorer::{ExploredEndpoint, PreingestionState, SwitchFirmwareUpdateState};

use super::rack_firmware::firmware_artifact_access_token;
use super::{ComponentManager, PreingestionManagerStatic, SwitchFirmwareDependencies};
use crate::errors::{PreingestionManagerError, PreingestionManagerResult};

/// The rack, profile and firmware-object JSON that select a switch's updates,
/// with the artifact access token the firmware object names.
struct FirmwareSource<'a> {
    identity: PreIngestionSwitchRmsIdentity,
    profile: &'a RackProfile,
    config_json: String,
    access_token: Option<String>,
}

/// The switch BMC a phase acts on. The preingestion loop logs returned errors
/// without the endpoint, so every message names the BMC by MAC and IP.
#[derive(Clone, Copy)]
struct SwitchBmc {
    mac: MacAddress,
    ip: IpAddr,
}

impl fmt::Display for SwitchBmc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "switch BMC {} at {}", self.mac, self.ip)
    }
}

impl SwitchBmc {
    /// Names this BMC in an error, keeping a single `internal error:` prefix.
    fn error(self, error: PreingestionManagerError) -> PreingestionManagerError {
        let detail = match error {
            PreingestionManagerError::Internal { message } => message,
            other => other.to_string(),
        };
        PreingestionManagerError::internal(format!("{self}: {detail}"))
    }
}

impl PreingestionManagerStatic {
    /// Starts a switch's firmware-object update from `CheckFirmware`, as
    /// `start_rack_firmware` does for a rack compute tray. Returns `false`, so
    /// the standard firmware check decides, for any other endpoint or state and
    /// for a switch without a firmware source.
    pub(super) async fn start_switch_firmware(
        &self,
        endpoint: &ExploredEndpoint,
    ) -> PreingestionManagerResult<bool> {
        // The firmware check also runs from other states. Only a switch that
        // finished password and TLS setup has reached `CheckFirmware`.
        if !endpoint.report.is_switch()
            || !matches!(
                endpoint.preingestion_state,
                PreingestionState::CheckFirmware
            )
        {
            return Ok(false);
        }
        let bmc = self.switch_bmc(endpoint).await?;

        async {
            // Without a firmware source the switch skips firmware and NVOS, as
            // switch reprovisioning does for a rack whose profile has no
            // firmware object.
            let Some(source) = self.switch_firmware_source(bmc).await? else {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    "Switch has no firmware source; skipping switch firmware and NVOS updates"
                );
                return Ok(false);
            };
            self.submit_switch_firmware_object(bmc, source).await?;
            Ok(true)
        }
        .await
        .map_err(|error| bmc.error(error))
    }

    pub(super) async fn update_switch_firmware(
        &self,
        endpoint: &ExploredEndpoint,
        update_state: &SwitchFirmwareUpdateState,
    ) -> PreingestionManagerResult<()> {
        use SwitchFirmwareUpdateState::*;

        let bmc = self.switch_bmc(endpoint).await?;

        async {
            if !endpoint.report.is_switch() {
                return Err(PreingestionManagerError::internal(
                    "switch firmware preingestion requires a switch endpoint".to_string(),
                ));
            }

            match update_state {
                FirmwareObject {
                    job_id: Some(job_id),
                } => self.poll_switch_firmware_object(bmc, job_id).await,
                FirmwareObject { job_id: None } => {
                    self.fail_unsaved_switch_job(bmc, "firmware-object").await
                }
                Nvos {
                    job_id: Some(job_id),
                    ..
                } => self.poll_switch_nvos(bmc, job_id).await,
                Nvos {
                    job_id: None,
                    backend_job_submitted: false,
                } => self.submit_switch_nvos(bmc).await,
                Nvos {
                    job_id: None,
                    backend_job_submitted: true,
                } => self.fail_unsaved_switch_job(bmc, "NVOS").await,
                PasswordRecovery {
                    job_id: None,
                    nvos_failure,
                } => {
                    self.submit_switch_password_recovery(bmc, nvos_failure.as_deref())
                        .await
                }
                PasswordRecovery {
                    job_id: Some(job_id),
                    nvos_failure,
                } => {
                    self.poll_switch_password_recovery(bmc, job_id, nvos_failure.as_deref())
                        .await
                }
            }
        }
        .await
        .map_err(|error| bmc.error(error))
    }

    /// Reads the switch BMC's MAC from its interface and checks that the
    /// switch does not exist yet.
    async fn switch_bmc(
        &self,
        endpoint: &ExploredEndpoint,
    ) -> PreingestionManagerResult<SwitchBmc> {
        let address = endpoint.address;
        // Without the interface the BMC MAC is unknown, so these errors name the IP only.
        let Some(interface) = db::machine_interface::find_by_ip(&self.database_connection, address)
            .await
            .map_err(|error| {
                PreingestionManagerError::internal(format!(
                    "switch firmware preingestion could not read the BMC interface at {address}: {error}"
                ))
            })?
        else {
            return Err(PreingestionManagerError::internal(format!(
                "switch firmware preingestion found no BMC interface at {address}, so the BMC MAC is unknown"
            )));
        };
        let bmc = SwitchBmc {
            mac: interface.mac_address,
            ip: address,
        };
        // Switch creation links the BMC interface in the same transaction.
        if let Some(switch_id) = &interface.switch_id {
            return Err(bmc.error(PreingestionManagerError::internal(format!(
                "switch {switch_id} already exists; firmware preingestion must finish before switch creation",
            ))));
        }
        Ok(bmc)
    }

    /// Submits the firmware object and moves the switch to wait for its job.
    async fn submit_switch_firmware_object(
        &self,
        bmc: SwitchBmc,
        source: FirmwareSource<'_>,
    ) -> PreingestionManagerResult<()> {
        let Some(manager) = self
            .switch_firmware_dependencies()?
            .rack_firmware_update_manager
            .as_deref()
        else {
            return self
                .fail_switch_firmware(
                    bmc,
                    "rack firmware update manager not configured".to_string(),
                )
                .await;
        };
        let switch_endpoint = self.switch_firmware_endpoint(bmc).await?;

        tracing::info!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            rack_id = %source.identity.rack_id,
            "Submitting switch firmware-object update during preingestion"
        );
        // Saved as submitted first, so a restart or failed save after RMS
        // accepts the update fails preingestion instead of submitting it twice.
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::FirmwareObject { job_id: None },
        )
        .await?;
        let submission = tokio::time::timeout(
            self.switch_firmware_submission_timeout,
            manager.start_firmware_update(RackFirmwareUpdateRequest {
                rack_id: &source.identity.rack_id,
                profile: source.profile,
                config_json: &source.config_json,
                // Without a token RMS receives its no-auth value.
                access_token: source.access_token.as_deref(),
                force_update: false,
                components: &[],
                machines: Vec::new(),
                switches: vec![firmware_device_info(&switch_endpoint)],
            }),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS switch firmware-object submission exceeded the {}-second deadline; reconcile the RMS job before retrying pre-ingestion",
                self.switch_firmware_submission_timeout.as_secs(),
            )))
        });

        let job = match submission {
            Ok(job) => job,
            Err(error) if should_resubmit(&error) => {
                return self
                    .resubmit_switch_update(bmc, PreingestionState::CheckFirmware, error.into())
                    .await;
            }
            Err(error) => {
                return self
                    .fail_switch_firmware(
                        bmc,
                        format!("switch firmware-object submission failed: {error}"),
                    )
                    .await;
            }
        };
        // RMS answered without a job for the switch: it rejected the switch,
        // or accepted work that cannot be polled. A resubmission could overlap
        // that work, so preingestion fails for the operator to reconcile, as
        // rack compute-tray preingestion does for a failed RMS result.
        let parent_job = job
            .job_id
            .map(|job_id| format!("; RMS returned parent job {job_id}"))
            .unwrap_or_default();
        let switch = job.switches.into_iter().next();
        let Some(job_id) = switch.as_ref().and_then(|switch| switch.job_id.clone()) else {
            let detail = switch
                .and_then(|switch| switch.error_message)
                .unwrap_or_else(|| "RMS omitted the switch from its response".to_string());
            return self
                .fail_switch_firmware(
                    bmc,
                    format!(
                        "RMS returned no job for the switch firmware-object update: {detail}{parent_job}; reconcile the RMS job before retrying pre-ingestion"
                    ),
                )
                .await;
        };
        tracing::info!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            backend_job_id = %job_id,
            "Switch firmware-object update was accepted"
        );
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::FirmwareObject {
                job_id: Some(job_id),
            },
        )
        .await
    }

    async fn poll_switch_firmware_object(
        &self,
        bmc: SwitchBmc,
        job_id: &str,
    ) -> PreingestionManagerResult<()> {
        let Some(manager) = self
            .switch_firmware_dependencies()?
            .rack_firmware_update_manager
            .as_deref()
        else {
            return self
                .fail_switch_firmware(
                    bmc,
                    "rack firmware update manager not configured".to_string(),
                )
                .await;
        };
        let job = FirmwareUpgradeJob {
            switches: vec![FirmwareUpgradeDeviceStatus {
                node_id: bmc.mac.to_string(),
                mac: bmc.mac.to_string(),
                bmc_ip: bmc.ip.to_string(),
                status: FirmwareProgressState::InProgress,
                job_id: Some(job_id.to_string()),
                parent_job_id: None,
                error_message: None,
            }],
            ..Default::default()
        };
        let polled = tokio::time::timeout(
            self.switch_firmware_status_timeout,
            manager.get_firmware_update_status(&job),
        )
        .await
        .unwrap_or_else(|error| Err(ComponentManagerError::Unavailable(error.to_string())))?;
        let Some(device) = polled.switches.into_iter().next() else {
            return Err(PreingestionManagerError::internal(format!(
                "RMS firmware status for job {job_id} omitted the switch"
            )));
        };

        match device.status {
            FirmwareProgressState::Completed => {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    backend_job_id = %job_id,
                    "Switch firmware-object update completed; starting NVOS update"
                );
                self.set_switch_firmware_update_state(
                    bmc.ip,
                    SwitchFirmwareUpdateState::Nvos {
                        job_id: None,
                        backend_job_submitted: false,
                    },
                )
                .await
            }
            FirmwareProgressState::Failed => {
                self.fail_switch_firmware(
                    bmc,
                    format!(
                        "switch firmware-object job {job_id} failed: {}",
                        device
                            .error_message
                            .as_deref()
                            .unwrap_or("RMS supplied no error detail")
                    ),
                )
                .await
            }
            // A lost job stays in progress with its diagnostic, as it does for
            // switch reprovisioning.
            state => {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    backend_job_id = %job_id,
                    job_state = ?state,
                    error = device.error_message.as_deref(),
                    "Waiting for switch firmware-object update"
                );
                Ok(())
            }
        }
    }

    async fn submit_switch_nvos(&self, bmc: SwitchBmc) -> PreingestionManagerResult<()> {
        let Some(source) = self.switch_firmware_source(bmc).await? else {
            return self
                .fail_switch_firmware(
                    bmc,
                    "rack profile firmware object is unavailable while the switch is waiting for NVOS update"
                        .to_string(),
                )
                .await;
        };
        let Some(manager) = self
            .switch_firmware_dependencies()?
            .nvos_update_manager
            .as_deref()
        else {
            return self
                .fail_switch_firmware(bmc, "RMS client not configured".to_string())
                .await;
        };
        let switch_endpoint = self.switch_firmware_endpoint(bmc).await?;

        tracing::info!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            rack_id = %source.identity.rack_id,
            "Submitting switch NVOS update during preingestion"
        );
        // Saved as submitted first, so a restart or failed save after RMS
        // accepts the update fails preingestion instead of submitting it twice.
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::Nvos {
                job_id: None,
                backend_job_submitted: true,
            },
        )
        .await?;
        let submission = tokio::time::timeout(
            self.switch_firmware_submission_timeout,
            manager.start_nvos_update(NvosUpdateRequest {
                rack_id: &source.identity.rack_id,
                profile: source.profile,
                config_json: &source.config_json,
                // An empty token sends RMS its no-auth value.
                access_token: source.access_token.as_deref().unwrap_or_default(),
                switches: vec![firmware_device_info(&switch_endpoint)],
            }),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ComponentManagerError::OperationOutcomeUnknown(format!(
                "RMS switch NVOS submission exceeded the {}-second deadline; reconcile the RMS job before retrying pre-ingestion",
                self.switch_firmware_submission_timeout.as_secs(),
            )))
        });

        let unsubmitted = PreingestionState::SwitchFirmwareUpdate {
            update_state: SwitchFirmwareUpdateState::Nvos {
                job_id: None,
                backend_job_submitted: false,
            },
        };
        let job = match submission {
            Ok(job) => job,
            Err(error) if should_resubmit(&error) => {
                return self
                    .resubmit_switch_update(bmc, unsubmitted, error.into())
                    .await;
            }
            Err(error) => {
                return self
                    .fail_switch_firmware(bmc, format!("switch NVOS submission failed: {error}"))
                    .await;
            }
        };
        // RMS answered without a job for the switch, including its parent job,
        // so preingestion fails for the operator to reconcile rather than
        // resubmit over work RMS may have accepted.
        let switch = job.switches.into_iter().next();
        let Some(job_id) = switch.as_ref().and_then(|switch| switch.job_id.clone()) else {
            let detail = switch
                .and_then(|switch| switch.error_message)
                .unwrap_or_else(|| "RMS omitted the switch from its response".to_string());
            return self
                .fail_switch_firmware(
                    bmc,
                    format!(
                        "RMS returned no job for the switch NVOS update: {detail}; reconcile the RMS job before retrying pre-ingestion"
                    ),
                )
                .await;
        };
        tracing::info!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            backend_job_id = %job_id,
            "Switch NVOS update was accepted"
        );
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::Nvos {
                job_id: Some(job_id),
                backend_job_submitted: true,
            },
        )
        .await
    }

    async fn poll_switch_nvos(
        &self,
        bmc: SwitchBmc,
        job_id: &str,
    ) -> PreingestionManagerResult<()> {
        let Some(manager) = self
            .switch_firmware_dependencies()?
            .nvos_update_manager
            .as_deref()
        else {
            return self
                .fail_switch_firmware(bmc, "RMS client not configured".to_string())
                .await;
        };
        let job = NvosUpdateJob {
            switches: vec![NvosUpdateSwitchStatus {
                node_id: bmc.mac.to_string(),
                mac: bmc.mac.to_string(),
                bmc_ip: bmc.ip.to_string(),
                status: "in_progress".to_string(),
                job_id: Some(job_id.to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let polled = tokio::time::timeout(
            self.switch_firmware_status_timeout,
            manager.get_nvos_update_status(&job),
        )
        .await
        .unwrap_or_else(|error| Err(ComponentManagerError::Unavailable(error.to_string())))?;
        let Some(switch) = polled.switches.into_iter().next() else {
            return Err(PreingestionManagerError::internal(format!(
                "RMS NVOS status for job {job_id} omitted the switch"
            )));
        };

        // An install can reset the password rotated before it, and RMS also
        // reports a job it lost as failed although the install may have
        // finished. The desired password is therefore verified, or restored,
        // after either outcome, as switch reprovisioning does; a failed job
        // then fails preingestion once recovery finishes.
        let nvos_failure = match switch.status.as_str() {
            "completed" => None,
            "failed" => Some(format!(
                "switch NVOS job {job_id} failed: {}",
                switch
                    .error_message
                    .as_deref()
                    .unwrap_or("RMS supplied no error detail")
            )),
            state => {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    backend_job_id = %job_id,
                    job_state = state,
                    error = switch.error_message.as_deref(),
                    "Waiting for switch NVOS update"
                );
                return Ok(());
            }
        };
        tracing::info!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            backend_job_id = %job_id,
            nvos_failure = nvos_failure.as_deref(),
            "Switch NVOS update ended; recovering the desired NVOS password"
        );
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::PasswordRecovery {
                job_id: None,
                nvos_failure,
            },
        )
        .await
    }

    /// Submits the stored NVOS credential as both current and target password.
    /// RMS verifies it first and recovers it only when the image reset it.
    async fn submit_switch_password_recovery(
        &self,
        bmc: SwitchBmc,
        nvos_failure: Option<&str>,
    ) -> PreingestionManagerResult<()> {
        let switch_manager = self.switch_component_manager()?;
        let Some(credentials) = switch_manager
            .credential_manager
            .get_credentials(&CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: bmc.mac,
            })
            .await?
        else {
            return Err(PreingestionManagerError::internal(
                "no desired NVOS credentials are stored".to_string(),
            ));
        };
        let Credentials::UsernamePassword { password, .. } = &credentials;
        let password = password.clone();
        let mut switch_endpoint = self.switch_firmware_endpoint(bmc).await?;
        switch_endpoint.nvos_credentials = credentials;

        // Resubmitting the same password is safe, so submission errors retry.
        let job_id = tokio::time::timeout(
            self.switch_firmware_submission_timeout,
            switch_manager
                .component_manager
                .ensure_switch_password_rotation(&switch_endpoint, &password),
        )
        .await
        .unwrap_or_else(|_| {
            Err(ComponentManagerError::OperationOutcomeUnknown(
                "RMS NVOS password recovery submission exceeded its deadline".to_string(),
            ))
        })?;
        if job_id.trim().is_empty() {
            return Err(PreingestionManagerError::internal(
                "NVOS password recovery submission returned an empty job ID".to_string(),
            ));
        }
        self.set_switch_firmware_update_state(
            bmc.ip,
            SwitchFirmwareUpdateState::PasswordRecovery {
                job_id: Some(job_id),
                nvos_failure: nvos_failure.map(str::to_owned),
            },
        )
        .await
    }

    async fn poll_switch_password_recovery(
        &self,
        bmc: SwitchBmc,
        job_id: &str,
        nvos_failure: Option<&str>,
    ) -> PreingestionManagerResult<()> {
        let switch_manager = self.switch_component_manager()?;
        let status = tokio::time::timeout(
            self.switch_firmware_status_timeout,
            switch_manager
                .component_manager
                .get_switch_password_rotation_job_status(job_id),
        )
        .await
        .unwrap_or_else(|error| Err(ComponentManagerError::Unavailable(error.to_string())))?;

        match status {
            SwitchPasswordRotationState::Pending => {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    %job_id,
                    "Waiting for NVOS password recovery"
                );
                Ok(())
            }
            SwitchPasswordRotationState::Completed => {
                if let Some(nvos_failure) = nvos_failure {
                    return self
                        .fail_switch_firmware(bmc, nvos_failure.to_string())
                        .await;
                }
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    "Switch firmware and NVOS updates completed; firmware preingestion is complete"
                );
                self.set_preingestion_state(bmc.ip, PreingestionState::Complete)
                    .await
            }
            SwitchPasswordRotationState::Failed => {
                let mut reason = format!("NVOS password recovery job {job_id} failed");
                if let Some(nvos_failure) = nvos_failure {
                    reason = format!("{reason} after {nvos_failure}");
                }
                self.fail_switch_firmware(bmc, reason).await
            }
            // The backend lost the job; resubmit the same password.
            SwitchPasswordRotationState::NotFound | SwitchPasswordRotationState::Unknown => {
                tracing::info!(
                    bmc_mac_address = %bmc.mac,
                    bmc_ip_address = %bmc.ip,
                    %job_id,
                    ?status,
                    "Resubmitting NVOS password recovery"
                );
                self.set_switch_firmware_update_state(
                    bmc.ip,
                    SwitchFirmwareUpdateState::PasswordRecovery {
                        job_id: None,
                        nvos_failure: nvos_failure.map(str::to_owned),
                    },
                )
                .await
            }
        }
    }

    /// Resolves the switch's rack profile from its expected rack and fetches
    /// the profile's firmware object. `None` means there is no firmware source.
    async fn switch_firmware_source(
        &self,
        bmc: SwitchBmc,
    ) -> PreingestionManagerResult<Option<FirmwareSource<'_>>> {
        let dependencies = self.switch_firmware_dependencies()?;
        let Some(identity) = db::expected_switch::find_rms_identities_by_bmc_macs(
            &self.database_connection,
            &[bmc.mac],
        )
        .await?
        .pop() else {
            tracing::info!(
                bmc_mac_address = %bmc.mac,
                bmc_ip_address = %bmc.ip,
                "Expected switch has no rack; no firmware source"
            );
            return Ok(None);
        };
        let Some(profile) = identity
            .rack_profile_id
            .as_ref()
            .and_then(|profile_id| dependencies.rack_profiles.get(profile_id.as_str()))
        else {
            tracing::info!(
                bmc_mac_address = %bmc.mac,
                bmc_ip_address = %bmc.ip,
                rack_id = %identity.rack_id,
                "Rack profile is missing or unknown; no firmware source"
            );
            return Ok(None);
        };
        let Some(firmware_object) = profile.firmware_object.as_ref() else {
            tracing::info!(
                bmc_mac_address = %bmc.mac,
                bmc_ip_address = %bmc.ip,
                rack_id = %identity.rack_id,
                "Rack profile has no firmware object; no firmware source"
            );
            return Ok(None);
        };
        // A token or fetch failure leaves the state unchanged so the next
        // iteration retries, as it does for a rack compute tray.
        let reader = self.credential_reader.as_deref().ok_or_else(|| {
            PreingestionManagerError::internal(
                "the credential reader is unavailable for switch firmware updates".to_string(),
            )
        })?;
        let access_token = firmware_artifact_access_token(reader, firmware_object)
            .await
            .map_err(PreingestionManagerError::internal)?;
        let config_json = dependencies
            .firmware_object_fetcher
            .fetch(firmware_object.url.as_str(), firmware_object.fetch_timeout)
            .await
            .map_err(|error| {
                PreingestionManagerError::internal(format!(
                    "firmware object for rack {} is unavailable: {error}",
                    identity.rack_id
                ))
            })?;
        Ok(Some(FirmwareSource {
            identity,
            profile,
            config_json,
            access_token,
        }))
    }

    async fn switch_firmware_endpoint(
        &self,
        bmc: SwitchBmc,
    ) -> PreingestionManagerResult<SwitchEndpoint> {
        let switch_manager = self.switch_component_manager()?;
        Ok(resolve_pre_ingestion_switch_endpoints(
            &self.database_connection,
            switch_manager.credential_manager.as_ref(),
            &[bmc.mac],
            None,
        )
        .await?
        .pop()
        .ok_or_else(|| {
            PreingestionManagerError::internal(
                "switch endpoint resolution returned no result".to_string(),
            )
        })?
        .endpoint?)
    }

    fn switch_component_manager(&self) -> PreingestionManagerResult<&ComponentManager> {
        self.component_manager.as_ref().ok_or_else(|| {
            PreingestionManagerError::internal(
                "the component manager is unavailable for switch firmware updates".to_string(),
            )
        })
    }

    fn switch_firmware_dependencies(
        &self,
    ) -> PreingestionManagerResult<&SwitchFirmwareDependencies> {
        Ok(&self.switch_component_manager()?.switch_firmware)
    }

    async fn set_switch_firmware_update_state(
        &self,
        address: IpAddr,
        update_state: SwitchFirmwareUpdateState,
    ) -> PreingestionManagerResult<()> {
        self.set_preingestion_state(
            address,
            PreingestionState::SwitchFirmwareUpdate { update_state },
        )
        .await
    }

    /// Restores the state saved before submission and returns `error`, so the
    /// next iteration resubmits.
    async fn resubmit_switch_update(
        &self,
        bmc: SwitchBmc,
        unsubmitted: PreingestionState,
        error: PreingestionManagerError,
    ) -> PreingestionManagerResult<()> {
        self.set_preingestion_state(bmc.ip, unsubmitted).await?;
        Err(error)
    }

    /// Fails an update that was saved as submitted but has no saved job ID:
    /// RMS may be running a job that a resubmission would duplicate.
    async fn fail_unsaved_switch_job(
        &self,
        bmc: SwitchBmc,
        update: &str,
    ) -> PreingestionManagerResult<()> {
        self.fail_switch_firmware(
            bmc,
            format!(
                "switch {update} submission outcome is ambiguous because no job ID was persisted; reconcile the RMS job before retrying pre-ingestion"
            ),
        )
        .await
    }

    /// Fails preingestion with a reason that names the BMC.
    async fn fail_switch_firmware(
        &self,
        bmc: SwitchBmc,
        detail: String,
    ) -> PreingestionManagerResult<()> {
        let reason = format!("{bmc}: {detail}");
        tracing::error!(
            bmc_mac_address = %bmc.mac,
            bmc_ip_address = %bmc.ip,
            %reason,
            "Switch firmware preingestion failed"
        );
        self.set_preingestion_state(bmc.ip, PreingestionState::Failed { reason })
            .await
    }
}

/// Whether the next iteration resubmits after a firmware-object or NVOS
/// submission error. Only an internal error, such as RMS being unreachable,
/// is resubmitted. Any other error fails preingestion:
/// - RMS rejected the request. RMS does not say whether a rejection, such as
///   an unknown inventory profile, is permanent, so the same request would
///   likely be rejected on every iteration.
/// - The request is invalid, so every resubmission would fail.
/// - The submission passed its deadline, so RMS may already be running it.
///
/// Switch reprovisioning instead fails every firmware-object submission error
/// and retries NVOS rejections. Preingestion runs unattended for each
/// discovered switch, so it rides out an RMS outage rather than failing every
/// switch submitted during it.
fn should_resubmit(error: &ComponentManagerError) -> bool {
    matches!(error, ComponentManagerError::Internal(_))
}

/// Describes a pre-ingestion switch to RMS. Its BMC MAC is the RMS node ID
/// until the switch has an ID of its own.
fn firmware_device_info(endpoint: &SwitchEndpoint) -> FirmwareUpgradeDeviceInfo {
    let Credentials::UsernamePassword {
        username: bmc_username,
        password: bmc_password,
    } = &endpoint.bmc_credentials;
    let Credentials::UsernamePassword {
        username: os_username,
        password: os_password,
    } = &endpoint.nvos_credentials;
    FirmwareUpgradeDeviceInfo {
        node_id: endpoint.bmc_mac.to_string(),
        mac: endpoint.bmc_mac.to_string(),
        bmc_ip: endpoint.bmc_ip.to_string(),
        bmc_username: bmc_username.clone(),
        bmc_password: bmc_password.clone(),
        os_mac: Some(endpoint.nvos_mac.to_string()),
        os_ip: Some(endpoint.nvos_ip.to_string()),
        os_username: Some(os_username.clone()),
        os_password: Some(os_password.clone()),
        os_hostname: endpoint.nvos_host_name.clone(),
    }
}
