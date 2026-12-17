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

use bmc_drivers::CatalogError;
use bmc_platform::{Bios, DriverOutcome, PlatformError};
use bmc_runtime::BoundDriver;
use carbide_instrument::Instrumentation;
use carbide_redfish::libredfish::{
    emit_dpu_uefi_password_setup_skipped_if_needed, redact_passwords,
};
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::Redfish;
use serde_json::json;
use tracing::warn;

use crate::BackendBmc;
use crate::convert::platform_error;
use crate::status::idrac_outcome;

impl BackendBmc {
    /// See [`bmc_runtime::ConnectedBmc::bios`].
    pub fn bios(&self) -> Result<BackendBios<'_>, CatalogError> {
        match self {
            Self::Libredfish(client) => Ok(BackendBios::Libredfish(client.as_ref())),
            Self::Drivers(bmc) => bmc.bios().map(BackendBios::Drivers),
        }
    }

    /// Whether the BIOS retries booting indefinitely, `None` on a platform
    /// without the setting, including one whose drivers mark BIOS
    /// unsupported.
    pub async fn infinite_boot_enabled(&self) -> Result<Option<bool>, PlatformError> {
        match self.bios() {
            Ok(bios) => bios.infinite_boot_enabled().await,
            Err(CatalogError::Unsupported { .. }) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// The BIOS operations of a [`BackendBmc`].
pub enum BackendBios<'a> {
    Libredfish(&'a dyn Redfish),
    Drivers(BoundDriver<'a, dyn Bios<RedfishBmc>, RedfishBmc>),
}

impl BackendBios<'_> {
    /// See [`Bios::change_uefi_password`]. Redacts both passwords from any
    /// returned error.
    pub async fn change_uefi_password(
        &self,
        current_password: &str,
        new_password: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        match self {
            Self::Libredfish(client) => client
                .change_uefi_password(current_password, new_password)
                .await
                .map(idrac_outcome)
                .map_err(|err| {
                    platform_error(redact_passwords(err, &[current_password, new_password]))
                }),
            Self::Drivers(bios) => {
                bios.change_uefi_password(current_password, new_password)
                    .await
            }
        }
    }

    /// See [`Bios::clear_uefi_password`]. Redacts `current_password` from any
    /// returned error.
    pub async fn clear_uefi_password(
        &self,
        current_password: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        match self {
            Self::Libredfish(client) => client
                .clear_uefi_password(current_password)
                .await
                .map(idrac_outcome)
                .map_err(|err| platform_error(redact_passwords(err, &[current_password]))),
            Self::Drivers(bios) => bios.clear_uefi_password(current_password).await,
        }
    }

    /// Whether a DPU's BIOS exposes a UEFI password, emitting the skip event
    /// through `instrumentation` when it does not. The drivers decide by model
    /// instead: BlueField-4 refuses [`Self::change_uefi_password`] as
    /// `Unsupported`, and BlueField-3 always writes it.
    pub async fn dpu_exposes_uefi_password(
        &self,
        instrumentation: &Instrumentation,
    ) -> Result<bool, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let attributes = client.bios().await.map_err(platform_error)?;
                Ok(!emit_dpu_uefi_password_setup_skipped_if_needed(
                    &attributes,
                    instrumentation,
                ))
            }
            Self::Drivers(_) => Ok(true),
        }
    }

    /// See [`Bios::reset`].
    pub async fn reset(&self) -> Result<DriverOutcome, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                // Perform the standard BIOS reset
                client
                    .reset_bios()
                    .await
                    .map(|()| DriverOutcome::complete())
                    .map_err(platform_error)?;

                // For GB200/GB300 hosts, also reset the EGM hypervisor reserved memory to 0
                // This ensures tenant-specific EGM settings are cleared during host sanitization
                let system = client.get_system().await.map_err(platform_error)?;
                let model = system.model.as_deref().unwrap_or("");
                if (model.contains("GB200") || model.contains("GB300"))
                    && let Err(e) = client
                        .set_bios(HashMap::from([(
                            "EGMHypervisorReservedMemory".to_string(),
                            json!(0),
                        )]))
                        .await
                {
                    warn!(
                        host_model = model,
                        error = %e,
                        "failed to reset EGM hypervisor reserved memory"
                    );
                }

                Ok(DriverOutcome::complete())
            }
            Self::Drivers(bios) => bios.reset().await,
        }
    }

    /// See [`Bios::infinite_boot_enabled`].
    pub async fn infinite_boot_enabled(&self) -> Result<Option<bool>, PlatformError> {
        match self {
            Self::Libredfish(client) => client
                .is_infinite_boot_enabled()
                .await
                .map_err(platform_error),
            Self::Drivers(bios) => bios.infinite_boot_enabled().await,
        }
    }

    /// See [`Bios::enable_infinite_boot`].
    pub async fn enable_infinite_boot(&self) -> Result<DriverOutcome, PlatformError> {
        match self {
            Self::Libredfish(client) => client
                .enable_infinite_boot()
                .await
                .map(|()| DriverOutcome::complete())
                .map_err(platform_error),
            Self::Drivers(bios) => bios.enable_infinite_boot().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use carbide_redfish::libredfish::RedfishClientPool;
    use carbide_redfish::libredfish::test_support::RedfishSim;
    use carbide_utils::redfish::BmcAccessInfo;
    use mac_address::MacAddress;

    use super::*;

    #[tokio::test]
    async fn libredfish_bios_change_and_clear_uefi_password_complete() {
        let sim = Arc::new(RedfishSim::default());
        let access = BmcAccessInfo {
            host: "127.0.0.1".to_string(),
            port: Some(443),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 2]),
        };
        let bmc = BackendBmc::from(
            sim.client_by_info(&access)
                .await
                .expect("sim client builds"),
        );

        let changed = bmc
            .bios()
            .expect("bios")
            .change_uefi_password("old-uefi", "new-uefi")
            .await
            .expect("change_uefi_password succeeds");
        assert_eq!(changed, DriverOutcome::complete());

        let cleared = bmc
            .bios()
            .expect("bios")
            .clear_uefi_password("new-uefi")
            .await
            .expect("clear_uefi_password succeeds");
        assert_eq!(cleared, DriverOutcome::complete());
    }
}
