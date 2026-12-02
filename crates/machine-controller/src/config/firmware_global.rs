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

use std::path::PathBuf;

use carbide_firmware::downloader::FirmwareDownloadConfig;
use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_utils::config::as_duration;
use chrono::Duration;
use duration_str::deserialize_duration_chrono;
use serde::{Deserialize, Serialize};

/// Global firmware management settings controlling
/// update policies, concurrency, and retry behavior.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FirmwareGlobal {
    /// Check NIC firmware during discovery. Defaults to false. Turning this off
    /// stops new flashes, including later restoration. A committed operation
    /// continues through verification and lockdown restoration. Enable only for
    /// qualified platforms after all Core and Scout instances support this flow
    /// and earlier hardware commands have settled. Changes require a Core restart.
    #[serde(default)]
    pub nic_firmware_updates_enabled: bool,
    /// Default-empty exact DMI `sys_vendor`/`product_name` and card PN/PSID
    /// allow-list. Each field must be 1–256 UTF-8 bytes, with no surrounding
    /// whitespace or control characters. Duplicate four-field entries are rejected.
    /// Every changed card must match an entry with the same execution options for the host.
    #[serde(default, deserialize_with = "deserialize_nic_firmware_platforms")]
    pub nic_firmware_platforms: Vec<model::machine::nic_firmware::NicFirmwarePlatform>,
    /// Enables automatic host firmware updates via the
    /// background firmware manager.
    #[serde(default)]
    pub autoupdate: bool,
    /// Legacy field. Automatic host selection does not read it.
    #[serde(default)]
    pub host_enable_autoupdate: Vec<String>,
    /// Host machine IDs excluded from automatic host selection.
    #[serde(default)]
    pub host_disable_autoupdate: Vec<String>,
    /// Frequency at which the firmware manager checks for
    /// and applies updates.
    /// Default is 30 seconds.
    #[serde(
        default = "FirmwareGlobal::run_interval_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub run_interval: Duration,
    /// Maximum concurrent firmware uploads allowed.
    /// Default is 4.
    #[serde(default = "FirmwareGlobal::max_uploads_default")]
    pub max_uploads: usize,
    /// Maximum number of pre-ingestion endpoint tasks running concurrently
    /// within one pass. Use 1 through [`tokio::sync::Semaphore::MAX_PERMITS`].
    /// Zero stalls a nonempty pass; values above that maximum panic when
    /// the pass starts.
    /// Separate from Machine Update Manager capacity for managed hosts.
    /// Default is 16.
    #[serde(default = "FirmwareGlobal::concurrency_limit_default")]
    pub concurrency_limit: usize,
    /// Local directory where firmware binaries are stored.
    /// Default probes `/opt/nico/firmware` first (helm-chart layout), then
    /// falls back to `/opt/carbide/firmware` (forged kustomize layout) if
    /// the first doesn't exist. A deployer can pin either explicitly.
    #[serde(default = "FirmwareGlobal::firmware_directory_default")]
    pub firmware_directory: PathBuf,
    /// Writable directory used to cache downloaded firmware artifacts.
    #[serde(default = "FirmwareGlobal::firmware_download_cache_directory_default")]
    pub firmware_download_cache_directory: PathBuf,
    /// Shared cache-worker and HTTP transfer limits. Omitted settings use
    /// [`FirmwareDownloadConfig`] defaults; changes require a Core restart.
    #[serde(default)]
    pub downloads: FirmwareDownloadConfig,
    /// Maximum payload bytes in `firmware_download_cache_directory/digest-v1`, including partial
    /// files and active reservations. Defaults to 16 GiB; accepts 1 through
    /// 1 TiB and must be at least `downloads.max_download_bytes`. Active
    /// operations and readers prevent eviction. Legacy URL-cache entries are
    /// outside this limit. Changes require a Core restart.
    #[serde(default = "FirmwareGlobal::nic_firmware_cache_capacity_bytes_default")]
    pub nic_firmware_cache_capacity_bytes: u64,
    /// Site-wide policy for new NIC firmware operations: `site_cache` (default)
    /// uses authenticated Core delivery; `direct` uses anonymous origin HTTP(S).
    /// Changes require a Core restart. The update manager copies this choice
    /// into each new operation before Scout can change hardware.
    /// Saved operations retain their frozen mode; an omitted mode means
    /// `Direct`. Legacy host-script and DPU updates do not use this policy.
    #[serde(default = "FirmwareGlobal::nic_firmware_delivery_mode_default")]
    pub nic_firmware_delivery_mode: FirmwareDeliveryMode,
    /// Delay before retrying a failed host firmware
    /// upgrade.
    /// Default is 60 minutes.
    #[serde(
        default = "FirmwareGlobal::host_firmware_upgrade_retry_interval_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub host_firmware_upgrade_retry_interval: Duration,
    /// Restricts automatic host candidate discovery to top-level `Ready`
    /// when `true`. When `false`, discovery skips this state filter and
    /// still sorts `Ready` first. Other admission and execution gates apply.
    /// Core merges base, site, and `CARBIDE_API_` configuration before
    /// applying defaults: `true` if the merged `firmware_global` table
    /// omits this field, or `false` if that table is absent. A
    /// `[firmware_global.downloads]` section also creates the parent table.
    #[serde(default = "FirmwareGlobal::instance_updates_manual_tagging_default")]
    pub instance_updates_manual_tagging: bool,
    /// Disables retry logic after BMC resets during
    /// firmware operations.
    #[serde(default)]
    pub no_reset_retries: bool,
    /// Delay after GPU reboot before the HGX BMC can be
    /// accessed again.
    /// Default is 30 seconds.
    #[serde(
        default = "FirmwareGlobal::hgx_bmc_gpu_reboot_delay_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub hgx_bmc_gpu_reboot_delay: Duration,
    /// Forces all firmware upgrades to require explicit
    /// administrator approval.
    #[serde(default)]
    pub requires_manual_upgrade: bool,
    #[serde(default = "FirmwareGlobal::max_concurrent_bfb_copies_default")]
    pub max_concurrent_bfb_copies: usize,
}

impl FirmwareGlobal {
    fn nic_firmware_delivery_mode_default() -> FirmwareDeliveryMode {
        FirmwareDeliveryMode::SiteCache
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_default() -> Self {
        FirmwareGlobal {
            nic_firmware_updates_enabled: false,
            nic_firmware_platforms: Vec::new(),
            autoupdate: true,
            host_enable_autoupdate: vec![],
            host_disable_autoupdate: vec![],
            max_uploads: 4,
            run_interval: Duration::seconds(5),
            concurrency_limit: FirmwareGlobal::concurrency_limit_default(),
            firmware_directory: PathBuf::default(),
            firmware_download_cache_directory: PathBuf::default(),
            downloads: FirmwareDownloadConfig::default(),
            nic_firmware_cache_capacity_bytes:
                FirmwareGlobal::nic_firmware_cache_capacity_bytes_default(),
            nic_firmware_delivery_mode: FirmwareGlobal::nic_firmware_delivery_mode_default(),
            host_firmware_upgrade_retry_interval: Self::get_retry_interval(),
            instance_updates_manual_tagging: false,
            no_reset_retries: false,
            hgx_bmc_gpu_reboot_delay: FirmwareGlobal::hgx_bmc_gpu_reboot_delay_default(),
            requires_manual_upgrade: false,
            max_concurrent_bfb_copies: FirmwareGlobal::max_concurrent_bfb_copies_default(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn get_retry_interval() -> Duration {
        Duration::seconds(1)
    }
}

impl FirmwareGlobal {
    fn nic_firmware_cache_capacity_bytes_default() -> u64 {
        16 * 1024 * 1024 * 1024
    }

    pub fn instance_updates_manual_tagging_default() -> bool {
        true
    }
    pub fn run_interval_default() -> Duration {
        Duration::seconds(30)
    }
    pub fn max_uploads_default() -> usize {
        4
    }
    pub fn concurrency_limit_default() -> usize {
        16
    }
    pub fn firmware_directory_default() -> PathBuf {
        // Prefer the helm-chart layout (`/opt/nico/firmware`); fall back to
        // the forged-kustomize layout (`/opt/carbide/firmware`) if the
        // nico-style directory doesn't exist on disk yet.
        if std::path::Path::new("/opt/nico/firmware").exists() {
            return PathBuf::from("/opt/nico/firmware");
        }
        PathBuf::from("/opt/carbide/firmware")
    }
    pub fn firmware_download_cache_directory_default() -> PathBuf {
        PathBuf::from("/mnt/persistence/fw/download-cache")
    }
    pub fn host_firmware_upgrade_retry_interval_default() -> Duration {
        Duration::minutes(60)
    }
    pub fn hgx_bmc_gpu_reboot_delay_default() -> Duration {
        Duration::seconds(30)
    }
    pub fn max_concurrent_bfb_copies_default() -> usize {
        10
    }
}

impl Default for FirmwareGlobal {
    fn default() -> FirmwareGlobal {
        FirmwareGlobal {
            nic_firmware_updates_enabled: false,
            nic_firmware_platforms: Vec::new(),
            autoupdate: false,
            host_enable_autoupdate: vec![],
            host_disable_autoupdate: vec![],
            run_interval: FirmwareGlobal::run_interval_default(),
            max_uploads: FirmwareGlobal::max_uploads_default(),
            concurrency_limit: FirmwareGlobal::concurrency_limit_default(),
            firmware_directory: FirmwareGlobal::firmware_directory_default(),
            firmware_download_cache_directory:
                FirmwareGlobal::firmware_download_cache_directory_default(),
            downloads: FirmwareDownloadConfig::default(),
            nic_firmware_cache_capacity_bytes:
                FirmwareGlobal::nic_firmware_cache_capacity_bytes_default(),
            nic_firmware_delivery_mode: FirmwareGlobal::nic_firmware_delivery_mode_default(),
            host_firmware_upgrade_retry_interval:
                FirmwareGlobal::host_firmware_upgrade_retry_interval_default(),
            instance_updates_manual_tagging: false,
            no_reset_retries: false,
            hgx_bmc_gpu_reboot_delay: FirmwareGlobal::hgx_bmc_gpu_reboot_delay_default(),
            requires_manual_upgrade: false,
            max_concurrent_bfb_copies: FirmwareGlobal::max_concurrent_bfb_copies_default(),
        }
    }
}

fn deserialize_nic_firmware_platforms<'de, D>(
    deserializer: D,
) -> Result<Vec<model::machine::nic_firmware::NicFirmwarePlatform>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let platforms =
        Vec::<model::machine::nic_firmware::NicFirmwarePlatform>::deserialize(deserializer)?;
    let mut keys = std::collections::HashSet::new();
    for platform in &platforms {
        let fields = [
            &platform.sys_vendor,
            &platform.product_name,
            &platform.part_number,
            &platform.psid,
        ];
        if fields.iter().any(|value| {
            value.is_empty()
                || value.len() > 256
                || value.trim() != value.as_str()
                || value.chars().any(char::is_control)
        }) {
            return Err(D::Error::custom(
                "NIC platform identities require 1-256 UTF-8 bytes without surrounding whitespace or control characters",
            ));
        }
        if !keys.insert((
            platform.sys_vendor.clone(),
            platform.product_name.clone(),
            platform.part_number.clone(),
            platform.psid.clone(),
        )) {
            return Err(D::Error::custom("duplicate NIC firmware platform identity"));
        }
        platform.options.validate().map_err(D::Error::custom)?;
    }
    Ok(platforms)
}
