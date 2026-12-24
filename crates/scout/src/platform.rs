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

use std::fs::File;
use std::io::Write;
use std::path::Path;

use async_trait::async_trait;
use carbide_host_support::lldp_collector::{LldpCollectorResult, LldpNeighbor};
use carbide_host_support::registration::{DiscoveryRequest, register_with_client};
use carbide_instrument::Instrumentation;
use carbide_uuid::machine::MachineId;
use carbide_uuid::machine_validation::MachineValidationId;
use rpc::forge::MachineCleanupInfo;
use rpc::forge_agent_control_response::MachineValidation;
use rpc::protos::carbide_api_client::CarbideApiClient;
use smbioslib::{SMBiosSystemInformation, table_load_from_device};

use crate::cfg::Options;
use crate::deprovision::NicOptionRom;
use crate::discovery::DiscoveryKind;
use crate::service::{CloudInitOutcome, get_cloud_init_outcome, get_log_str};
use crate::{CarbideClientResult, deprovision, machine_validation, tpm};

const REBOOT_COMPLETED_PATH: &str = "/tmp/reboot_completed";

/// OS operations used by Scout's service and standalone command dispatcher.
#[async_trait]
pub trait ScoutPlatform: Send + Sync {
    async fn register_embedded(
        &self,
        client: &CarbideApiClient,
        request: DiscoveryRequest,
    ) -> CarbideClientResult<MachineId> {
        Ok(register_with_client(client, request).await?.machine_id)
    }

    fn registered(&self, _machine_id: MachineId) {}

    fn reports_lldp(&self) -> bool {
        true
    }

    /// A platform can decline local Mellanox access with a wire-visible reason.
    fn mlx_unavailable(&self) -> Option<&'static str> {
        None
    }

    fn inventory(&self) -> CarbideClientResult<rpc::DiscoveryInfo>;
    fn is_host(&self) -> bool;
    fn has_tpm(&self, path: &str) -> bool;
    fn reboot_reported(&self) -> bool;
    fn mark_reboot_reported(&self) -> std::io::Result<()>;
    fn log_tail(&self, max_bytes: usize) -> String;

    async fn cloud_init_outcome(&self) -> CloudInitOutcome;
    async fn lldp_neighbors(&self) -> LldpCollectorResult<Vec<LldpNeighbor>>;
    async fn prepare_discovery(
        &self,
        tpm_path: &str,
        kind: DiscoveryKind,
        option_rom: NicOptionRom,
    ) -> CarbideClientResult<()>;
    async fn cleanup(
        &self,
        machine_id: &MachineId,
        option_rom: NicOptionRom,
        instrumentation: &Instrumentation,
    ) -> CarbideClientResult<MachineCleanupInfo>;
    async fn validate(
        &self,
        config: &Options,
        machine_id: &MachineId,
        validation_id: MachineValidationId,
        task: MachineValidation,
        instrumentation: &Instrumentation,
    ) -> CarbideClientResult<()>;
}

pub(super) struct LinuxScout;

#[async_trait]
impl ScoutPlatform for LinuxScout {
    fn inventory(&self) -> CarbideClientResult<rpc::DiscoveryInfo> {
        Ok(carbide_host_support::hardware_enumeration::enumerate_hardware()?)
    }

    fn is_host(&self) -> bool {
        is_host()
    }

    fn has_tpm(&self, path: &str) -> bool {
        tpm::tpm_present(path)
    }

    fn reboot_reported(&self) -> bool {
        Path::new(REBOOT_COMPLETED_PATH).exists()
    }

    fn mark_reboot_reported(&self) -> std::io::Result<()> {
        let mut marker = File::create(REBOOT_COMPLETED_PATH).expect("creation failed");
        marker.write_all(format!("Reboot completed at {}", chrono::Utc::now()).as_bytes())
    }

    fn log_tail(&self, max_bytes: usize) -> String {
        get_log_str(max_bytes)
    }

    async fn cloud_init_outcome(&self) -> CloudInitOutcome {
        get_cloud_init_outcome().await
    }

    async fn lldp_neighbors(&self) -> LldpCollectorResult<Vec<LldpNeighbor>> {
        carbide_host_support::lldp_collector::collect_lldp_neighbors().await
    }

    async fn prepare_discovery(
        &self,
        tpm_path: &str,
        kind: DiscoveryKind,
        option_rom: NicOptionRom,
    ) -> CarbideClientResult<()> {
        deprovision::prepare_discovery(tpm_path, kind, option_rom).await
    }

    async fn cleanup(
        &self,
        machine_id: &MachineId,
        option_rom: NicOptionRom,
        instrumentation: &Instrumentation,
    ) -> CarbideClientResult<MachineCleanupInfo> {
        deprovision::do_cleanup(machine_id, option_rom, instrumentation).await
    }

    async fn validate(
        &self,
        config: &Options,
        machine_id: &MachineId,
        validation_id: MachineValidationId,
        task: MachineValidation,
        instrumentation: &Instrumentation,
    ) -> CarbideClientResult<()> {
        machine_validation::run(
            config,
            machine_id,
            validation_id,
            task.context,
            task.filter.map(Into::into).unwrap_or_default(),
            instrumentation,
        )
        .await
    }
}

fn is_host_from_product_names<'a>(product_names: impl IntoIterator<Item = &'a str>) -> bool {
    !product_names
        .into_iter()
        .any(|name| name.to_ascii_lowercase().contains("bluefield"))
}

/// Returns `true` when scout is running on a managed host (as opposed to a DPU).
pub(super) fn is_host() -> bool {
    match table_load_from_device() {
        Ok(data) => {
            let product_names = data
                .map(|sys_info: SMBiosSystemInformation| sys_info.product_name().to_string())
                .collect::<Vec<_>>();
            is_host_from_product_names(product_names.iter().map(String::as_str))
        }
        Err(_err) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_host_from_product_names_cases() {
        let cases: &[(&[&str], bool)] = &[
            (&["DGX H100"], true),
            (&["BlueField-3 DPU"], false),
            (&["NVIDIA Bluefield 2"], false),
            (&[""], true),
            (&["DGX H100", "BlueField-3 DPU"], false),
            (&["DGX H100", "Other Platform"], true),
        ];

        for (product_names, want_host) in cases {
            assert_eq!(
                is_host_from_product_names(product_names.iter().copied()),
                *want_host,
                "product_names={product_names:?}"
            );
        }
    }

    #[test]
    fn is_host_returns_bool_without_panicking() {
        let _ = is_host();
    }
}
