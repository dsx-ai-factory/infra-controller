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

use std::collections::HashSet;
use std::path::PathBuf;

use carbide_firmware::downloader::FirmwareDownloadConfig;
use carbide_libmlx_model::firmware::{
    DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS, DEFAULT_POST_RESET_VERIFY_TIMEOUT_SECONDS,
    FirmwareDeliveryMode, FirmwareSpec,
};
use carbide_utils::config::as_duration;
use chrono::Duration;
use duration_str::deserialize_duration_chrono;
use model::hardware_info::DmiData;
use model::machine::nic_firmware::initial::{
    NicFirmwarePreparationTarget, NicFirmwareQualificationError,
};
use model::machine::nic_firmware::{NicFirmwareActivation, NicFirmwareExecutionOptions};
use model::machine::{HostMachine, InstanceState, ManagedHostState};
use serde::{Deserialize, Serialize};

/// Global firmware management settings controlling
/// update policies, concurrency, and retry behavior.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FirmwareGlobal {
    /// Check selected NIC firmware during ingestion, release and idle maintenance.
    /// Also enroll new allocations with a tenant profile for a check before tenant boot.
    /// Defaults to false. Changes require a Core restart. Disabling allows admitted
    /// operations to finish. A pending check that needs a new flash waits for enablement.
    /// Upgrade every Core replica before enabling updates. Disabling preserves saved
    /// requests and allocation states that older Core versions cannot interpret.
    #[serde(default)]
    pub nic_firmware_updates_enabled: bool,
    /// Qualified host and NIC combinations for new flashes. An empty list
    /// qualifies no hardware. Each entry specifies its tested activation options.
    /// Identity fields contain 1–256 UTF-8 bytes, without surrounding whitespace
    /// or control characters. Vendor/product/part-number/PSID tuples must be unique.
    #[serde(default, deserialize_with = "deserialize_nic_firmware_platforms")]
    pub nic_firmware_platforms: Vec<NicFirmwarePlatform>,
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
    /// Changes require a Core restart. New operations save the delivery mode before flashing.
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
    /// Pause host firmware upgrades on MNNVL-capable hosts until the operator
    /// marks the platform's required manual firmware upgrade complete.
    #[serde(default)]
    pub requires_manual_upgrade: bool,
    #[serde(default = "FirmwareGlobal::max_concurrent_bfb_copies_default")]
    pub max_concurrent_bfb_copies: usize,
}

impl FirmwareGlobal {
    /// Exclude legacy-managed cards before a write or a tenant handoff. DPA provisioning
    /// can replace even an already-current tenant image. Only writes require a qualified platform.
    ///
    /// # Arguments
    /// * `host` - Host state identifying a tenant handoff and inventory supplying the DMI.
    /// * `selected` - All selected firmware, including cards already current.
    /// * `changes` - Selected targets that need a write with shared execution options.
    /// * `legacy_pairs` - Firmware part numbers and PSIDs owned by the legacy updater.
    pub fn initial_nic_firmware_options<'a>(
        &self,
        host: &HostMachine,
        selected: impl IntoIterator<Item = &'a FirmwareSpec>,
        changes: &[NicFirmwarePreparationTarget],
        legacy_pairs: &[(String, String)],
    ) -> Result<Option<NicFirmwareExecutionOptions>, NicFirmwareQualificationError> {
        let tenant_handoff = matches!(
            host.state.value,
            ManagedHostState::Assigned {
                instance_state: InstanceState::CheckingNicFirmware { .. },
            }
        );
        if (tenant_handoff || !changes.is_empty())
            && selected
                .into_iter()
                .any(|firmware| legacy_supernic_owns_firmware(firmware, legacy_pairs))
        {
            return Err(NicFirmwareQualificationError::Policy(
                "selected card also has a legacy SuperNIC firmware profile",
            ));
        }
        let Some(first) = changes.first() else {
            return Ok(None);
        };
        let dmi = host
            .status
            .hardware_info
            .as_ref()
            .and_then(|info| info.dmi_data.as_ref());
        let cards = changes.iter().map(|target| {
            let firmware = &target.resolution.entry.firmware;
            (firmware.part_number.as_str(), firmware.psid.as_str())
        });
        let Some(identified) = dmi
            .filter(|dmi| !dmi.sys_vendor.trim().is_empty() && !dmi.product_name.trim().is_empty())
        else {
            // Wait only if filling the missing DMI fields could qualify all
            // requested writes on the same configured platform.
            let first = &first.resolution.entry.firmware;
            let possible = self.nic_firmware_platforms.iter().any(|entry| {
                entry.part_number == first.part_number
                    && entry.psid == first.psid
                    && entry.may_match_dmi(dmi)
                    && self
                        .nic_firmware_execution_options(
                            &entry.sys_vendor,
                            &entry.product_name,
                            cards.clone(),
                        )
                        .is_ok()
            });
            return Err(if possible {
                NicFirmwareQualificationError::MissingDmi
            } else {
                NicFirmwareQualificationError::Policy(
                    "selected NIC firmware is not qualified for this platform",
                )
            });
        };
        self.nic_firmware_execution_options(&identified.sys_vendor, &identified.product_name, cards)
            .map(Some)
            .map_err(NicFirmwareQualificationError::Policy)
    }

    /// Choose the qualified execution options for all cards that need a flash.
    /// One host operation can use only one set of options. Keep the first
    /// entry's original values when later entries spell out equivalent defaults.
    fn nic_firmware_execution_options<'a>(
        &self,
        sys_vendor: &str,
        product_name: &str,
        cards: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<NicFirmwareExecutionOptions, &'static str> {
        let mut options = None;
        for (part_number, psid) in cards {
            let platform = self
                .nic_firmware_platforms
                .iter()
                .find(|entry| entry.identity() == [sys_vendor, product_name, part_number, psid])
                .ok_or("selected NIC firmware is not qualified for this platform")?;
            let first = *options.get_or_insert(&platform.options);
            if first != &platform.options
                && effective_options(first) != effective_options(&platform.options)
            {
                return Err("selected cards require conflicting firmware execution options");
            }
        }
        options.cloned().ok_or("no NIC firmware targets")
    }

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

/// Whether the legacy SuperNIC writer owns the hardware pair selected for generic firmware.
///
/// # Arguments
/// * `firmware` - Selected image whose part number and PSID identify the card model.
/// * `legacy_pairs` - Profile keys from the site's enabled legacy SuperNIC writer.
pub(crate) fn legacy_supernic_owns_firmware(
    firmware: &FirmwareSpec,
    legacy_pairs: &[(String, String)],
) -> bool {
    legacy_pairs
        .iter()
        .any(|(part, psid)| part == &firmware.part_number && psid == &firmware.psid)
}

/// One qualified pairing of a host's DMI identity and the card's part number and PSID.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePlatform {
    /// Host DMI system vendor, matched literally.
    pub sys_vendor: String,
    /// Host DMI product name paired with the system vendor.
    pub product_name: String,
    /// Reported NIC part number, matched together with its PSID.
    pub part_number: String,
    /// Firmware parameter-set identifier for the approved board.
    pub psid: String,
    /// Activation and verification policy qualified for this combination.
    pub options: NicFirmwareExecutionOptions,
}

impl NicFirmwarePlatform {
    /// Missing DMI fields leave a platform possible. Every reported field must match.
    fn may_match_dmi(&self, dmi: Option<&DmiData>) -> bool {
        dmi.is_none_or(|dmi| {
            (dmi.sys_vendor.trim().is_empty() || self.sys_vendor == dmi.sys_vendor)
                && (dmi.product_name.trim().is_empty() || self.product_name == dmi.product_name)
        })
    }

    fn identity(&self) -> [&str; 4] {
        [
            &self.sys_vendor,
            &self.product_name,
            &self.part_number,
            &self.psid,
        ]
    }
}

fn deserialize_nic_firmware_platforms<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<NicFirmwarePlatform>, D::Error> {
    use serde::de::Error;

    let platforms = Vec::<NicFirmwarePlatform>::deserialize(deserializer)?;
    let mut identities = HashSet::new();
    for platform in &platforms {
        let identity = platform.identity();
        if identity.iter().any(|value| {
            value.is_empty()
                || value.len() > 256
                || value.trim() != *value
                || value.chars().any(char::is_control)
        }) {
            return Err(D::Error::custom(
                "NIC firmware platform identity fields must contain 1–256 UTF-8 bytes without surrounding whitespace or control characters",
            ));
        }
        if !identities.insert(identity) {
            return Err(D::Error::custom("duplicate NIC firmware platform identity"));
        }
        platform.options.validate().map_err(D::Error::custom)?;
    }
    Ok(platforms)
}

fn effective_options(options: &NicFirmwareExecutionOptions) -> NicFirmwareExecutionOptions {
    let mut effective = options.clone();
    if let NicFirmwareActivation::CardReset {
        post_reset_verify_retry_interval_seconds: interval,
        post_reset_verify_timeout_seconds: timeout,
        ..
    } = &mut effective.activation
    {
        let verify = options.verify_image || options.verify_version;
        *interval =
            verify.then(|| interval.unwrap_or(DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS));
        *timeout = verify.then(|| timeout.unwrap_or(DEFAULT_POST_RESET_VERIFY_TIMEOUT_SECONDS));
    }
    effective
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Legacy ownership prevents writes, but must not strand an already-current host.
    #[test]
    fn initial_nic_firmware_legacy_overlap_only_blocks_writes() {
        use carbide_test_support::Outcome::{FailsWith, Yields};
        use carbide_test_support::scenarios;
        use model::test_support::{machine_snapshot, nic_firmware};

        let mut host: HostMachine = machine_snapshot::host_machine().into();
        // An incomplete DMI record can arrive before the platform is identified.
        let dmi = host
            .status
            .hardware_info
            .as_mut()
            .unwrap()
            .dmi_data
            .as_mut()
            .unwrap();
        dmi.sys_vendor = "known vendor".into();
        dmi.product_name.clear();
        let target = nic_firmware::target();
        let firmware = &target.resolution.entry.firmware;
        let legacy = vec![(firmware.part_number.clone(), firmware.psid.clone())];
        let changed = NicFirmwarePreparationTarget {
            selector: target.selector.clone(),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution.clone(),
            lockdown: None,
        };
        let check = |(needs_write, legacy_owner, vendor): (bool, bool, Option<&str>)| {
            let global = FirmwareGlobal {
                nic_firmware_platforms: vendor
                    .into_iter()
                    .map(|vendor| NicFirmwarePlatform {
                        sys_vendor: vendor.into(),
                        product_name: "qualified product".into(),
                        part_number: firmware.part_number.clone(),
                        psid: firmware.psid.clone(),
                        options: nic_firmware::operation().options,
                    })
                    .collect(),
                ..Default::default()
            };
            global.initial_nic_firmware_options(
                &host,
                [firmware],
                if needs_write {
                    std::slice::from_ref(&changed)
                } else {
                    &[]
                },
                if legacy_owner { &legacy } else { &[] },
            )
        };
        scenarios!(check:
            // No write needs qualification or exclusive firmware ownership.
            "already current" { (false, true, None) => Yields(None) }
            // The legacy owner rules out this write even before Scout identifies the host.
            "legacy owns write" {
                (true, true, None) => FailsWith(NicFirmwareQualificationError::Policy(
                    "selected card also has a legacy SuperNIC firmware profile"
                ))
            }
            // The product could still identify the qualified platform.
            "product not reported" { (true, false, Some("known vendor")) => FailsWith(NicFirmwareQualificationError::MissingDmi) }
            // A later report cannot qualify a known vendor mismatch.
            "known vendor excluded" { (true, false, Some("other vendor")) => FailsWith(
                NicFirmwareQualificationError::Policy("selected NIC firmware is not qualified for this platform")
            ) }
            // Clearing the last platform while DPU maintenance runs rules out every write.
            "platforms removed" { (true, false, None) => FailsWith(
                NicFirmwareQualificationError::Policy("selected NIC firmware is not qualified for this platform")
            ) }
        );
    }

    /// DPA provisioning can flash an already-current tenant card after the generic handoff.
    #[test]
    fn current_tenant_image_requires_exclusive_firmware_ownership() {
        use carbide_test_support::Outcome::{FailsWith, Yields};
        use carbide_test_support::scenarios;
        use carbide_uuid::instance::InstanceId;
        use model::machine::nic_firmware::initial::NicFirmwarePreparation;
        use model::test_support::{machine_snapshot, nic_firmware};

        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.state.value = ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware {
                instance_id: InstanceId::new(),
                preparation: NicFirmwarePreparation::awaiting_inventory(chrono::Utc::now()),
            },
        };
        let firmware = nic_firmware::target().resolution.entry.firmware;
        let check = |psid: &str| {
            let legacy = [(firmware.part_number.clone(), psid.to_owned())];
            FirmwareGlobal::default().initial_nic_firmware_options(&host, [&firmware], &[], &legacy)
        };
        scenarios!(check:
            // Only the exact part number and PSID give the legacy writer this card.
            "legacy owns the selected card" { firmware.psid.as_str() => FailsWith(
                NicFirmwareQualificationError::Policy("selected card also has a legacy SuperNIC firmware profile")
            ) }
            // S-VPC can still manage cards with other firmware profiles at the site.
            "legacy owns a different PSID" { "other-psid" => Yields(None) }
        );
    }

    /// Every changed card must qualify with the same effective execution policy.
    #[test]
    fn initial_nic_firmware_options_require_one_qualified_policy() {
        let options = NicFirmwareExecutionOptions {
            verify_image: false,
            verify_version: true,
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_retry_interval_seconds: None,
                post_reset_verify_timeout_seconds: None,
            },
        };
        let platform = |psid: &str, options| NicFirmwarePlatform {
            sys_vendor: "vendor".into(),
            product_name: "host".into(),
            part_number: "card".into(),
            psid: psid.into(),
            options,
        };
        let with_interval = |seconds| NicFirmwareExecutionOptions {
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_retry_interval_seconds: Some(seconds),
                post_reset_verify_timeout_seconds: None,
            },
            ..options.clone()
        };
        let global = FirmwareGlobal {
            nic_firmware_platforms: vec![
                platform("implicit", options.clone()),
                // Explicit defaults preserve the first selected representation.
                platform(
                    "explicit",
                    with_interval(DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS),
                ),
                // Timing differences matter even when all verification flags agree.
                platform(
                    "different",
                    with_interval(DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS + 1),
                ),
            ],
            ..Default::default()
        };
        let select = |host, ids: [&str; 2]| {
            global.nic_firmware_execution_options("vendor", host, ids.map(|id| ("card", id)))
        };
        assert_eq!(select("host", ["implicit", "explicit"]), Ok(options));
        assert_eq!(
            select("host", ["implicit", "different"]),
            Err("selected cards require conflicting firmware execution options")
        );
        for (host, ids) in [
            // A matching card alone does not qualify a different host.
            ("other", ["implicit", "explicit"]),
            // Qualification of one target does not authorize its unlisted peer.
            ("host", ["implicit", "unknown"]),
        ] {
            assert_eq!(
                select(host, ids),
                Err("selected NIC firmware is not qualified for this platform"),
                "host {host}, targets {ids:?}"
            );
        }
    }
}
