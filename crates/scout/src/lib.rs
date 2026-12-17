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

use std::num::ParseIntError;

use carbide_utils::cmd::CmdError;
use carbide_uuid::machine::InvalidMachineType;
use once_cell::sync::Lazy;
use tokio::sync::RwLock;

mod attestation;
mod cfg;
mod client;
mod deprovision;
mod discovery;
mod firmware_staging;
mod firmware_upgrade;
mod lldp_report;
mod machine_validation;
mod metrics;
mod mlx_access;
mod mlx_device;
mod mlx_lockdown;
mod nic_firmware_preflight;
mod platform;
mod register;
mod runtime;
mod service;
mod stream;
mod tpm;

pub use cfg::Options;
pub use deprovision::NicOptionRom;
pub use discovery::DiscoveryKind;
pub use platform::ScoutPlatform;
pub use runtime::ScoutRuntime;
use service::truncate;
pub use service::{CloudInitOutcome, ScoutTimings, run_cli};
#[cfg(test)]
use service::{
    collect_and_publish_mlx_observations, collect_mlx_observations, run_as_service, run_standalone,
};

struct DevEnv {
    in_qemu: bool,
}
static IN_QEMU_VM: Lazy<RwLock<DevEnv>> = Lazy::new(|| RwLock::new(DevEnv { in_qemu: false }));
const MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE: usize = 1500;

#[derive(thiserror::Error, Debug)]
pub enum CarbideClientError {
    #[error("generic error: {0}")]
    GenericError(String),

    #[error("generic transport error {0}")]
    TransportError(String),

    #[error("generic tonic status error {0}")]
    TonicStatusError(#[from] tonic::Status),

    #[error("regex error {0}")]
    RegexError(#[from] regex::Error),

    #[error("StdIo error {0}")]
    StdIo(#[from] std::io::Error),

    #[error("hardware enumeration error: {0}")]
    HardwareEnumerationError(
        #[from] carbide_host_support::hardware_enumeration::HardwareEnumerationError,
    ),

    #[error("registration error: {0}")]
    RegistrationError(#[from] carbide_host_support::registration::RegistrationError),

    /// Core rolled back the quote. Restart registration with a fresh challenge.
    #[error("attestation quote aborted: {0}")]
    AttestQuoteAborted(#[source] tonic::Status),

    #[error("subprocess failed: {0}")]
    SubprocessError(#[from] CmdError),

    #[error("NVME parsing failed: {0}")]
    NvmeParsingError(#[from] ParseIntError),

    #[error("TPM error: {0}")]
    TpmError(String),
}

pub type CarbideClientResult<T> = Result<T, CarbideClientError>;

impl From<InvalidMachineType> for CarbideClientError {
    fn from(value: InvalidMachineType) -> Self {
        Self::GenericError(format!("invalid machine type: {value}"))
    }
}
