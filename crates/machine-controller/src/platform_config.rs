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

//! The platform settings a host needs before it boots for provisioning: the
//! BMC's manager settings, the serial console, the BIOS settings, secure
//! boot off, and its boot interface first in the boot order, and the ones its
//! DPUs need. Each platform's drivers decide what those mean on it.

use std::collections::HashMap;

use bmc_backend::BackendBmc;
use bmc_platform::{
    BiosSettings, BiosStatus, BootInterfaceSelector, ConsoleState, DriverOutcome, ManagerSettings,
    OperationReference, PlatformError, PlatformIdentity, RshimState, SecureBootStatus, VendorJobId,
};
use bmc_runtime::ConnectedBmc;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::BiosProfileVendor;
use libredfish::model::service_root::RedfishVendor;
use model::machine::bios_settings::{BiosAttributes, BiosReadout};
use nv_redfish::schema::computer_system::{BootSource, BootSourceOverrideEnabled, BootUpdate};
use nv_redfish::schema::secure_boot::SecureBootUpdate;

use crate::config::{MachineStateHandlerSiteConfig, NamedBiosProfile};

mod legacy;

pub(crate) const BIOS_PROFILE_LABEL: &str = "bios-profile";

#[derive(Clone, Debug, PartialEq)]
pub enum BiosProfileSelection {
    SiteDefault,
    Named(BiosSettings),
    Fallback(String),
}

impl BiosProfileSelection {
    pub(crate) fn select(
        site_config: &MachineStateHandlerSiteConfig,
        name: Option<&str>,
        identity: &PlatformIdentity,
    ) -> Self {
        let Some(name) = name else {
            return Self::SiteDefault;
        };
        match site_config.named_bios_profiles.get(name) {
            Some(profile) => Self::matching(name, profile, identity),
            None => Self::undefined(name),
        }
    }

    pub(crate) fn undefined(name: &str) -> Self {
        Self::Fallback(format!(
            "bios-profile {name} is not defined in named_bios_profiles"
        ))
    }

    fn matching(name: &str, profile: &NamedBiosProfile, identity: &PlatformIdentity) -> Self {
        if let Some(fallback) =
            Self::vendor_mismatch(name, profile, identity.service_root.vendor.as_deref())
        {
            return fallback;
        }
        Self::matching_model(
            name,
            profile,
            identity
                .system
                .as_ref()
                .and_then(|system| system.model.as_deref()),
        )
    }

    pub(crate) fn vendor_mismatch(
        name: &str,
        profile: &NamedBiosProfile,
        vendor: Option<&str>,
    ) -> Option<Self> {
        let Some(vendor) = vendor else {
            return Some(Self::Fallback(format!(
                "bios-profile {name} is for vendor {} but the host BMC reports no vendor",
                profile.vendor
            )));
        };
        (!vendor.eq_ignore_ascii_case(&profile.vendor)).then(|| {
            Self::Fallback(format!(
                "bios-profile {name} is for vendor {} but the host BMC is {vendor}",
                profile.vendor
            ))
        })
    }

    pub(crate) fn matching_model(
        name: &str,
        profile: &NamedBiosProfile,
        model: Option<&str>,
    ) -> Self {
        let Some(model) = model else {
            return Self::Fallback(format!(
                "bios-profile {name} is for model {} but the host reports no model",
                profile.model
            ));
        };
        let model = model_key(model);
        if model != model_key(&profile.model) {
            return Self::Fallback(format!(
                "bios-profile {name} is for model {} but the host is {model}",
                profile.model
            ));
        }
        Self::Named(BiosSettings {
            attributes: profile.attributes.clone().into_iter().collect(),
        })
    }
}

fn model_key(model: &str) -> String {
    model.replace(' ', "_")
}

pub(crate) fn drivers_bios_profile(
    site_config: &MachineStateHandlerSiteConfig,
    host_labels: &HashMap<String, String>,
    identity: &PlatformIdentity,
) -> BiosProfileSelection {
    let bios_profile_label = host_labels.get(BIOS_PROFILE_LABEL).map(String::as_str);
    BiosProfileSelection::select(site_config, bios_profile_label, identity)
}

pub(crate) fn libredfish_applies_bios(vendor: RedfishVendor) -> bool {
    matches!(vendor, RedfishVendor::Dell | RedfishVendor::Lenovo)
}

pub(crate) async fn drivers_bios_readout(
    bmc: &ConnectedBmc<RedfishBmc>,
    site_config: &MachineStateHandlerSiteConfig,
    host_labels: &HashMap<String, String>,
    bios_settings: &BiosAttributes,
) -> (BiosAttributes, BiosReadout) {
    let bios_profile = drivers_bios_profile(site_config, host_labels, bmc.endpoint().identity());
    let effective =
        PlatformConfig::new(site_config, bmc, &bios_profile, bios_settings, None).bios_profile;
    let status = async { bmc.bios()?.status(&effective, None).await };
    let readout = match status.await {
        Ok(status) => {
            let mut current = effective.attributes.clone();
            for difference in status.differences {
                match difference.actual {
                    Some(actual) => current.insert(difference.key, actual),
                    None => current.remove(&difference.key),
                };
            }
            BiosReadout::Reported {
                current,
                pending: BiosAttributes::new(),
            }
        }
        Err(PlatformError::Unsupported) => BiosReadout::Unsupported(
            "the host's BIOS driver does not take BIOS settings".to_string(),
        ),
        Err(error) => BiosReadout::Unread(error.to_string()),
    };
    (effective.attributes, readout)
}

/// The vendor job `outcome` started, which the host must wait for before
/// restarting; other work is not waited on.
pub fn vendor_job_id(outcome: &DriverOutcome) -> Option<VendorJobId> {
    outcome.references().find_map(|reference| match reference {
        OperationReference::VendorJob { job_id, .. } => Some(job_id.clone()),
        OperationReference::RedfishTask { .. } => None,
    })
}

/// The platform settings for one host.
struct PlatformConfig {
    bios_profile: BiosSettings,
    manager_profile: ManagerSettings,
    boot_interface: Option<BootInterfaceSelector>,
}

impl PlatformConfig {
    /// The settings for the host behind `bmc`, which boots from
    /// `boot_interface` when it has one.
    fn new(
        site_config: &MachineStateHandlerSiteConfig,
        bmc: &ConnectedBmc<RedfishBmc>,
        bios_profile: &BiosProfileSelection,
        bios_settings: &BiosAttributes,
        boot_interface: Option<&BootInterfaceTarget>,
    ) -> Self {
        let (site_bios_profile, manager_profile) =
            legacy::profiles(site_config, bmc.endpoint().identity());
        let mut bios_profile = match bios_profile {
            BiosProfileSelection::Named(settings) => settings.clone(),
            BiosProfileSelection::SiteDefault | BiosProfileSelection::Fallback(_) => {
                site_bios_profile
            }
        };
        bios_profile.attributes.extend(bios_settings.clone());
        Self {
            bios_profile,
            manager_profile,
            boot_interface: boot_interface.map(BootInterfaceSelector::from),
        }
    }
}

/// Writes every platform setting the platform supports, in order. Settings
/// take effect on the next host restart, which must wait for the returned
/// BIOS work. Work the other writes start is not waited on.
///
/// Secure boot is written after the BIOS because a BIOS write may clear the
/// configuration work the BMC has queued. A BMC may refuse the secure boot
/// write while that BIOS work is pending; the BIOS work is still returned, and
/// secure boot is written once a later apply finds the BIOS settings in effect.
///
/// libredfish reports a host without a boot interface as an error, which
/// stands only when the host has some of its `expected_dpu_count` DPUs.
pub async fn apply(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
    bios_profile: &BiosProfileSelection,
    libredfish_bios_profiles: &BiosProfileVendor,
    bios_settings: &BiosAttributes,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
) -> Result<DriverOutcome, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::apply(
                client.as_ref(),
                site_config,
                libredfish_bios_profiles,
                boot_interface,
                expected_dpu_count,
            )
            .await
        }
        BackendBmc::Drivers(bmc) => {
            apply_through_drivers(
                bmc,
                site_config,
                bios_profile,
                bios_settings,
                boot_interface,
            )
            .await
        }
    }
}

/// [`apply`] through the drivers.
pub async fn apply_through_drivers(
    bmc: &ConnectedBmc<RedfishBmc>,
    site_config: &MachineStateHandlerSiteConfig,
    bios_profile: &BiosProfileSelection,
    bios_settings: &BiosAttributes,
    boot_interface: Option<&BootInterfaceTarget>,
) -> Result<DriverOutcome, PlatformError> {
    let config = PlatformConfig::new(
        site_config,
        bmc,
        bios_profile,
        bios_settings,
        boot_interface,
    );
    let apply_settings = async {
        bmc.bmc_control()?
            .apply_settings(&config.manager_profile)
            .await
    };
    let setup_console = async { bmc.console()?.setup().await };
    let apply_bios = async {
        bmc.bios()?
            .apply(&config.bios_profile, config.boot_interface.as_ref())
            .await
    };
    let disable_secure_boot = async {
        if bmc.secure_boot()?.status().await? != SecureBootStatus::Enabled {
            return Ok(DriverOutcome::complete());
        }
        bmc.secure_boot()?
            .set(
                &SecureBootUpdate::builder()
                    .with_secure_boot_enable(false)
                    .build(),
            )
            .await
    };
    unless_unsupported(apply_settings.await, DriverOutcome::complete())?;
    unless_unsupported(setup_console.await, DriverOutcome::complete())?;
    let bios = unless_unsupported(apply_bios.await, DriverOutcome::complete())?;
    after_pending_bios(
        bios,
        unless_unsupported(disable_secure_boot.await, DriverOutcome::complete()),
    )
}

/// The `bios` work `apply` returns once the secure boot write that followed
/// it answered `secure_boot`. A failed write fails `apply` only when no BIOS
/// work is pending, since failing would lose the work the host must wait for.
fn after_pending_bios(
    bios: DriverOutcome,
    secure_boot: Result<DriverOutcome, PlatformError>,
) -> Result<DriverOutcome, PlatformError> {
    match secure_boot {
        Err(error) if matches!(bios, DriverOutcome::Accepted { .. }) => {
            tracing::warn!(
                %error,
                "disabling secure boot failed while BIOS work is pending; a later apply retries it"
            );
            Ok(bios)
        }
        secure_boot => secure_boot.map(|_| bios),
    }
}

/// Whether every platform setting the platform reports is in effect.
pub(crate) async fn in_effect(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
    host_labels: &HashMap<String, String>,
    bios_settings: &BiosAttributes,
    boot_interface: Option<&BootInterfaceTarget>,
) -> Result<bool, PlatformError> {
    let bmc = match bmc {
        BackendBmc::Libredfish(client) => {
            return legacy::in_effect(client.as_ref(), boot_interface).await;
        }
        BackendBmc::Drivers(bmc) => bmc,
    };
    let bios_profile = drivers_bios_profile(site_config, host_labels, bmc.endpoint().identity());
    let config = PlatformConfig::new(
        site_config,
        bmc,
        &bios_profile,
        bios_settings,
        boot_interface,
    );
    let secure_boot_disabled =
        async { Ok(bmc.secure_boot()?.status().await? == SecureBootStatus::Disabled) };
    let settings_applied = async { Ok(bmc.bmc_control()?.settings_status().await?.is_applied) };
    let console_enabled =
        async { Ok(bmc.console()?.status().await?.state == ConsoleState::Enabled) };
    let bios_applied = async {
        Ok(bios_in_effect(
            &bmc.bios()?
                .status(&config.bios_profile, config.boot_interface.as_ref())
                .await?,
            bios_settings,
        ))
    };
    Ok(unless_unsupported(secure_boot_disabled.await, true)?
        && unless_unsupported(settings_applied.await, true)?
        && unless_unsupported(console_enabled.await, true)?
        && unless_unsupported(bios_applied.await, true)?)
}

fn bios_in_effect(status: &BiosStatus, bios_settings: &BiosAttributes) -> bool {
    status
        .differences
        .iter()
        .all(|difference| bios_settings.contains_key(&difference.key))
}

fn bios_settings_hold(status: &BiosStatus, bios_settings: &BiosAttributes) -> bool {
    status
        .differences
        .iter()
        .filter(|difference| bios_settings.contains_key(&difference.key))
        .all(|difference| difference.actual.is_none())
}

pub(crate) async fn bios_settings_in_effect(
    bmc: &BackendBmc,
    bios_settings: &BiosAttributes,
) -> Result<bool, PlatformError> {
    if bios_settings.is_empty() {
        return Ok(true);
    }
    let bmc = match bmc {
        BackendBmc::Libredfish(client) => {
            return legacy::bios_settings_in_effect(client.as_ref(), bios_settings).await;
        }
        BackendBmc::Drivers(bmc) => bmc,
    };
    let settings = BiosSettings {
        attributes: bios_settings.clone(),
    };
    let status = async { bmc.bios()?.status(&settings, None).await };
    unless_unsupported(
        status
            .await
            .map(|status| bios_settings_hold(&status, bios_settings)),
        true,
    )
}

/// Puts `boot_interface`'s HTTP boot option first in the host's persistent
/// boot order. The order takes effect on the next host restart, which must
/// wait for the returned work. See [`apply`] for `expected_dpu_count`.
pub async fn configure_boot_order(
    bmc: &BackendBmc,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
) -> Result<DriverOutcome, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::configure_boot_order(client.as_ref(), boot_interface, expected_dpu_count).await
        }
        BackendBmc::Drivers(bmc) => configure_boot_order_through_drivers(bmc, boot_interface).await,
    }
}

/// [`configure_boot_order`] through the drivers.
pub async fn configure_boot_order_through_drivers(
    bmc: &ConnectedBmc<RedfishBmc>,
    boot_interface: &BootInterfaceTarget,
) -> Result<DriverOutcome, PlatformError> {
    bmc.boot_order()?
        .configure(&BootInterfaceSelector::from(boot_interface))
        .await
}

/// Whether `boot_interface`'s HTTP boot option is first in the host's boot
/// order. Unlike the other settings, a platform without boot order support is
/// an error: the host could not boot for provisioning.
pub(crate) async fn boot_order_in_effect(
    bmc: &BackendBmc,
    boot_interface: &BootInterfaceTarget,
) -> Result<bool, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::boot_order_in_effect(client.as_ref(), boot_interface).await
        }
        BackendBmc::Drivers(bmc) => Ok(bmc
            .boot_order()?
            .status(&BootInterfaceSelector::from(boot_interface))
            .await?
            .is_configured()),
    }
}

/// What a DPU's BIOS reports of the DPU's platform settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DpuSettings {
    InEffect,
    Pending,
    /// The BIOS reports none of them, as before the DPU's UEFI finishes POST.
    Unreported,
}

impl From<&BiosStatus> for DpuSettings {
    fn from(status: &BiosStatus) -> Self {
        if status.is_applied {
            Self::InEffect
        } else if !status.differences.is_empty()
            && status.differences.iter().all(|diff| diff.actual.is_none())
        {
            Self::Unreported
        } else {
            Self::Pending
        }
    }
}

/// Writes a DPU's platform settings: its BIOS settings, the host's rshim
/// access off, and one UEFI HTTP boot. The BIOS settings take effect on the
/// next DPU restart.
pub(crate) async fn apply_dpu(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
) -> Result<(), PlatformError> {
    let bmc = match bmc {
        BackendBmc::Libredfish(client) => {
            return legacy::apply(
                client.as_ref(),
                site_config,
                &site_config.bios_profiles,
                None,
                1,
            )
            .await
            .map(drop);
        }
        BackendBmc::Drivers(bmc) => bmc,
    };
    let apply_bios = async { bmc.bios()?.apply(&BiosSettings::default(), None).await };
    let disable_host_rshim = async { bmc.dpu()?.set_host_rshim(RshimState::Disabled).await };
    unless_unsupported(apply_bios.await, DriverOutcome::complete())?;
    unless_unsupported(disable_host_rshim.await, DriverOutcome::complete())?;
    unless_unsupported(set_http_boot_once(bmc).await, DriverOutcome::complete())?;
    Ok(())
}

/// Boots the DPU behind `bmc` from UEFI HTTP once, on its next restart.
pub(crate) async fn boot_http_once(bmc: &BackendBmc) -> Result<(), PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => legacy::boot_http_once(client.as_ref()).await,
        BackendBmc::Drivers(bmc) => set_http_boot_once(bmc).await.map(drop),
    }
}

async fn set_http_boot_once(
    bmc: &ConnectedBmc<RedfishBmc>,
) -> Result<DriverOutcome, PlatformError> {
    bmc.boot_order()?
        .set_override(
            &BootUpdate::builder()
                .with_boot_source_override_target(BootSource::UefiHttp)
                .with_boot_source_override_enabled(BootSourceOverrideEnabled::Once)
                .build(),
        )
        .await
}

/// What the DPU behind `bmc` reports of its platform settings.
pub(crate) async fn dpu_settings(bmc: &BackendBmc) -> Result<DpuSettings, PlatformError> {
    let bmc = match bmc {
        BackendBmc::Libredfish(client) => return legacy::dpu_settings(client.as_ref()).await,
        BackendBmc::Drivers(bmc) => bmc,
    };
    let status = async {
        bmc.bios()?
            .status(&BiosSettings::default(), None)
            .await
            .map(|status| DpuSettings::from(&status))
    };
    unless_unsupported(status.await, DpuSettings::InEffect)
}

/// A setting the platform does not support has nothing to write and nothing
/// to check, so it yields `fallback`.
fn unless_unsupported<T>(
    result: Result<T, PlatformError>,
    fallback: T,
) -> Result<T, PlatformError> {
    match result {
        Err(PlatformError::Unsupported) => Ok(fallback),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwap;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, StatusCode, header};
    use axum::middleware::{self, Next};
    use axum::response::Response;
    use bmc_backend::idrac_job;
    use bmc_mock::injection::{Action, Rule, RuleId, Selector};
    use bmc_mock::test_support::{TEST_MAC_POOL, TestCallbacks, serve_https};
    use bmc_mock::{
        CombinedServer, HardwareType, HostMachineInfo, MachineInfo, MachineRouterOptions,
        machine_router,
    };
    use bmc_platform::{BiosDiff, ServiceRootIdentity, SystemIdentity};
    use bmc_runtime::{DriverConnector, DriverPools};
    use carbide_redfish::nv_redfish::NvRedfishClientPool;
    use carbide_secrets::credentials::Credentials;
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_test_support::value_scenarios;
    use carbide_utils::redfish::BmcAccessInfo;
    use libredfish::BiosProfileType;
    use libredfish::model::service_root::RedfishVendor;
    use model::site_explorer::{ComputerSystem, EndpointExplorationReport, Manager, ServiceRoot};
    use serde_json::{Value, json};

    use super::*;

    fn recipe(vendor: &str, model: &str, attributes: Value) -> NamedBiosProfile {
        NamedBiosProfile {
            vendor: vendor.to_string(),
            model: model.to_string(),
            attributes: serde_json::from_value(attributes).expect("an object"),
        }
    }

    fn bios_settings(attributes: Value) -> BiosSettings {
        BiosSettings {
            attributes: serde_json::from_value(attributes).expect("an object"),
        }
    }

    fn identity(vendor: Option<&str>, model: Option<&str>) -> PlatformIdentity {
        PlatformIdentity {
            service_root: ServiceRootIdentity {
                vendor: vendor.map(str::to_string),
                ..Default::default()
            },
            system: Some(SystemIdentity {
                model: model.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn named_bios_profiles_follow_the_label_and_host_identity() {
        let attributes = json!({"LogicalProc": "Disabled"});
        let site_config = MachineStateHandlerSiteConfig {
            named_bios_profiles: HashMap::from([
                (
                    "gpu-perf".to_string(),
                    recipe("Dell", "PowerEdge_XE9680", attributes.clone()),
                ),
                (
                    "gpu-perf-spaced".to_string(),
                    recipe("Dell", "PowerEdge XE9680", attributes.clone()),
                ),
                (
                    "hpe-perf".to_string(),
                    recipe("HPE", "ProLiant_XD685", attributes.clone()),
                ),
            ]),
            ..MachineStateHandlerSiteConfig::test_default()
        };
        let named = || BiosProfileSelection::Named(bios_settings(attributes.clone()));
        let fallback = |reason: &str| BiosProfileSelection::Fallback(reason.to_string());
        value_scenarios!(run = |(label, vendor, model)| BiosProfileSelection::select(
                &site_config,
                label,
                &identity(vendor, model),
            );
            "no label" {
                (None, Some("Dell"), Some("PowerEdge XE9680")) => BiosProfileSelection::SiteDefault,
            }
            "a recipe matching the host" {
                (Some("gpu-perf"), Some("Dell"), Some("PowerEdge XE9680")) => named(),
                (Some("gpu-perf"), Some("DELL"), Some("PowerEdge XE9680")) => named(),
                (Some("gpu-perf"), Some("Dell"), Some("PowerEdge_XE9680")) => named(),
                (Some("gpu-perf-spaced"), Some("Dell"), Some("PowerEdge XE9680")) => named(),
                (Some("hpe-perf"), Some("HPE"), Some("ProLiant XD685")) => named(),
            }
            "a recipe the host cannot take" {
                (Some("missing"), Some("Dell"), Some("PowerEdge XE9680"))
                    => fallback("bios-profile missing is not defined in named_bios_profiles"),
                (Some("gpu-perf"), Some("Lenovo"), Some("PowerEdge XE9680"))
                    => fallback("bios-profile gpu-perf is for vendor Dell but the host BMC is Lenovo"),
                (Some("gpu-perf"), Some("Dell"), Some("PowerEdge R760"))
                    => fallback("bios-profile gpu-perf is for model PowerEdge_XE9680 but the host is PowerEdge_R760"),
                (Some("gpu-perf"), None, Some("PowerEdge XE9680"))
                    => fallback("bios-profile gpu-perf is for vendor Dell but the host BMC reports no vendor"),
                (Some("gpu-perf"), Some("Dell"), None)
                    => fallback("bios-profile gpu-perf is for model PowerEdge_XE9680 but the host reports no model"),
            }
        );
    }

    #[test]
    fn the_drivers_pick_the_named_bios_profile_from_the_host_labels() {
        let site_config = MachineStateHandlerSiteConfig {
            named_bios_profiles: HashMap::from([(
                "gpu-perf".to_string(),
                NamedBiosProfile {
                    vendor: "HPE".to_string(),
                    model: "ProLiant_DL380a_Gen11".to_string(),
                    attributes: HashMap::from([(
                        "WorkloadProfile".to_string(),
                        json!("HighPerformanceCompute"),
                    )]),
                },
            )]),
            ..MachineStateHandlerSiteConfig::test_default()
        };
        let identity = PlatformIdentity {
            service_root: ServiceRootIdentity {
                vendor: Some("HPE".to_string()),
                ..Default::default()
            },
            system: Some(SystemIdentity {
                model: Some("ProLiant DL380a Gen11".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let labels = |bios_profile_label: Option<&str>| {
            let mut labels = HashMap::from([("rack".to_string(), "r12".to_string())]);
            if let Some(name) = bios_profile_label {
                labels.insert(BIOS_PROFILE_LABEL.to_string(), name.to_string());
            }
            labels
        };

        for (scenario, host_labels, expected) in [
            (
                "a labelled host with a matching recipe",
                labels(Some("gpu-perf")),
                BiosProfileSelection::Named(BiosSettings {
                    attributes: BTreeMap::from([(
                        "WorkloadProfile".to_string(),
                        json!("HighPerformanceCompute"),
                    )]),
                }),
            ),
            (
                "an unlabelled host",
                labels(None),
                BiosProfileSelection::SiteDefault,
            ),
            (
                "a label naming no recipe",
                labels(Some("missing")),
                BiosProfileSelection::Fallback(
                    "bios-profile missing is not defined in named_bios_profiles".to_string(),
                ),
            ),
        ] {
            assert_eq!(
                drivers_bios_profile(&site_config, &host_labels, &identity),
                expected,
                "{scenario}"
            );
        }
    }

    struct DriversHost {
        _server: CombinedServer,
        bmc: Box<ConnectedBmc<RedfishBmc>>,
        bios_writes: Arc<Mutex<Vec<Value>>>,
    }

    fn nv_pool() -> Arc<NvRedfishClientPool> {
        Arc::new(NvRedfishClientPool::new(Arc::new(ArcSwap::new(Arc::new(
            None,
        )))))
    }

    const BIOS: &str = "/redfish/v1/Systems/1/Bios";

    async fn hpe_drivers_host() -> DriversHost {
        let machine_info = {
            let mut pool = TEST_MAC_POOL.lock().unwrap();
            let ranges = pool.allocate_range_config().unwrap();
            MachineInfo::Host(HostMachineInfo::new(
                HardwareType::HpeProliantDl380aGen11,
                vec![],
                &mut pool,
                ranges,
            ))
        };
        let (router, state) = machine_router(
            &machine_info,
            Arc::new(TestCallbacks::default()),
            "test-host-id".to_string(),
            false,
            MachineRouterOptions::default(),
        );
        state.injection.upsert(Rule {
            id: RuleId::from("bios-settings-object"),
            selector: Selector::Path {
                method: Some("GET".to_string()),
                glob: BIOS.to_string(),
            },
            action: Action::JsonMerge(json!({
                "@Redfish.Settings": {"SettingsObject": {"@odata.id": BIOS}},
            })),
            remaining: None,
        });
        let bios_writes: Arc<Mutex<Vec<Value>>> = Arc::default();
        let recorded = bios_writes.clone();
        let router = router.layer(middleware::from_fn(move |request: Request, next: Next| {
            let recorded = recorded.clone();
            async move {
                let method = request.method().clone();
                if method != Method::POST && method != Method::PATCH {
                    return next.run(request).await;
                }
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, usize::MAX)
                    .await
                    .expect("the request body is readable");
                if method == Method::PATCH && parts.uri.path() == BIOS {
                    recorded
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).expect("a JSON body"));
                }
                let response = next.run(Request::from_parts(parts, Body::from(body))).await;
                if !response.status().is_success() {
                    return response;
                }
                let (mut parts, _) = response.into_parts();
                parts.status = StatusCode::NO_CONTENT;
                parts.headers.remove(header::CONTENT_LENGTH);
                parts.headers.remove(header::CONTENT_TYPE);
                Response::from_parts(parts, Body::empty())
            }
        }));
        let (server, base_url) = serve_https("named-bios-profile", router);
        let address = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            base_url.port().expect("the mock BMC names its port"),
        );
        let connector = DriverConnector::new(
            DriverPools {
                routed: nv_pool(),
                direct: nv_pool(),
            },
            Arc::new(TestCredentialManager::new(Credentials::new(
                "root", "password",
            ))),
            "machine-controller-test",
            bmc_drivers::built_in_rules(),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("the pools are in order");
        let report = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("HPE".to_string()),
                ..Default::default()
            }),
            managers: vec![Manager {
                id: "1".to_string(),
                ..Default::default()
            }],
            systems: vec![ComputerSystem {
                id: "1".to_string(),
                model: Some("ProLiant DL380a Gen11".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let access = BmcAccessInfo {
            host: address.ip().to_string(),
            port: Some(address.port()),
            mac_address: "02:00:00:00:00:0c".parse().unwrap(),
        };
        let bmc = connector
            .connect(&access, &report)
            .await
            .expect("the drivers connect to the mock BMC");
        DriversHost {
            _server: server,
            bmc: Box::new(bmc),
            bios_writes,
        }
    }

    #[tokio::test]
    async fn a_named_bios_profile_replaces_the_site_profile_for_apply_and_in_effect() {
        let site_profile = |attributes: Value| {
            HashMap::from([(
                RedfishVendor::Hpe,
                HashMap::from([(
                    "ProLiant_DL380a_Gen11".to_string(),
                    HashMap::from([(
                        BiosProfileType::Performance,
                        serde_json::from_value(attributes).expect("an object"),
                    )]),
                )]),
            )])
        };
        let site_config = MachineStateHandlerSiteConfig {
            bios_profiles: site_profile(
                json!({"UsbBoot": "Disabled", "WorkloadProfile": "GeneralPeakFrequencyCompute"}),
            ),
            oem_manager_profiles: site_profile(json!({"IPMIEnabled": true})),
            named_bios_profiles: HashMap::from([(
                "gpu-perf".to_string(),
                recipe(
                    "hpe",
                    "ProLiant DL380a Gen11",
                    json!({"WorkloadProfile": "HighPerformanceCompute"}),
                ),
            )]),
            ..MachineStateHandlerSiteConfig::test_default()
        };
        let host = hpe_drivers_host().await;
        let named = BiosProfileSelection::select(
            &site_config,
            Some("gpu-perf"),
            host.bmc.endpoint().identity(),
        );
        let manager_profile = ManagerSettings {
            attributes: BTreeMap::from([("IPMIEnabled".to_string(), json!(true))]),
        };

        for (scenario, bios_profile, expected) in [
            (
                "a named profile replaces the site entry",
                named.clone(),
                json!({"WorkloadProfile": "HighPerformanceCompute"}),
            ),
            (
                "a fallback keeps the site entry",
                BiosProfileSelection::Fallback("vendor mismatch".to_string()),
                json!({"UsbBoot": "Disabled", "WorkloadProfile": "GeneralPeakFrequencyCompute"}),
            ),
            (
                "no label keeps the site entry",
                BiosProfileSelection::SiteDefault,
                json!({"UsbBoot": "Disabled", "WorkloadProfile": "GeneralPeakFrequencyCompute"}),
            ),
        ] {
            let config = PlatformConfig::new(
                &site_config,
                &host.bmc,
                &bios_profile,
                &BiosAttributes::new(),
                None,
            );
            assert_eq!(config.bios_profile, bios_settings(expected), "{scenario}");
            assert_eq!(config.manager_profile, manager_profile, "{scenario}");
        }

        let site_config = MachineStateHandlerSiteConfig {
            oem_manager_profiles: HashMap::new(),
            ..site_config
        };
        let bmc = BackendBmc::Drivers(host.bmc);
        let host_labels = HashMap::from([(BIOS_PROFILE_LABEL.to_string(), "gpu-perf".to_string())]);
        assert!(
            !in_effect(
                &bmc,
                &site_config,
                &host_labels,
                &BiosAttributes::new(),
                None
            )
            .await
            .expect("the drivers read the platform settings"),
            "the named profile is not in effect before it is applied"
        );
        apply(
            &bmc,
            &site_config,
            &named,
            &site_config.bios_profiles,
            &BiosAttributes::new(),
            None,
            0,
        )
        .await
        .expect("the drivers apply the platform settings");
        let bios_writes = host.bios_writes.lock().unwrap().clone();
        assert!(
            bios_writes.iter().any(|write| {
                write["Attributes"]["WorkloadProfile"] == json!("HighPerformanceCompute")
            }),
            "the BIOS write carries the named attribute: {bios_writes:?}"
        );
        assert!(
            in_effect(
                &bmc,
                &site_config,
                &host_labels,
                &BiosAttributes::new(),
                None
            )
            .await
            .expect("the drivers read the platform settings"),
            "the named profile reads back as in effect"
        );
    }

    #[tokio::test]
    async fn the_drivers_read_bios_settings_layered_over_the_named_profile() {
        let site_config = MachineStateHandlerSiteConfig {
            named_bios_profiles: HashMap::from([(
                "gpu-perf".to_string(),
                recipe(
                    "hpe",
                    "ProLiant DL380a Gen11",
                    json!({"WorkloadProfile": "HighPerformanceCompute"}),
                ),
            )]),
            ..MachineStateHandlerSiteConfig::test_default()
        };
        let host = hpe_drivers_host().await;
        let host_labels = HashMap::from([(BIOS_PROFILE_LABEL.to_string(), "gpu-perf".to_string())]);
        let bios_settings = BTreeMap::from([
            ("WorkloadProfile".to_string(), json!("Custom")),
            ("NotAnAttribute".to_string(), json!("On")),
        ]);

        let (effective, readout) =
            drivers_bios_readout(&host.bmc, &site_config, &host_labels, &bios_settings).await;

        assert_eq!(effective, bios_settings);
        let BiosReadout::Reported { current, .. } = readout else {
            panic!("the drivers read the BIOS: {readout:?}");
        };
        assert_ne!(
            current.get("WorkloadProfile"),
            Some(&json!("Custom")),
            "the readout reports the host's value, not the desired one: {current:?}"
        );
        assert_eq!(current.get("NotAnAttribute"), None);
    }

    #[test]
    fn api_bios_settings_are_checked_apart_from_the_platform_settings() {
        let bios_settings = BTreeMap::from([("ApiSetting".to_string(), json!("On"))]);
        let difference = |key: &str, actual: Option<Value>| BiosDiff {
            key: key.to_string(),
            expected: json!("On"),
            actual,
        };
        let status = |differences: Vec<BiosDiff>| BiosStatus {
            is_applied: differences.is_empty(),
            differences,
        };
        value_scenarios!(run = |differences: Vec<BiosDiff>| {
            let status = status(differences);
            (
                bios_in_effect(&status, &bios_settings),
                bios_settings_hold(&status, &bios_settings),
            )
        };
            "no differences" {
                vec![] => (true, true),
            }
            "an API setting the BMC does not report" {
                vec![difference("ApiSetting", None)] => (true, true),
            }
            "an API setting with another value" {
                vec![difference("ApiSetting", Some(json!("Off")))] => (true, false),
            }
            "a platform setting with another value" {
                vec![difference("ProfileSetting", Some(json!("Off")))] => (false, true),
            }
        );
    }

    #[test]
    fn a_failed_secure_boot_write_keeps_pending_bios_work() {
        let job = || {
            DriverOutcome::accepted(idrac_job(
                VendorJobId::new("JID_42".to_string()).expect("nonempty"),
            ))
        };
        let refused = || PlatformError::NotReady {
            message: "SYS011".to_string(),
        };
        value_scenarios!(run = |(bios, secure_boot)| after_pending_bios(bios, secure_boot);
            "the secure boot write succeeds" {
                (job(), Ok(DriverOutcome::complete())) => Ok(job()),
                (DriverOutcome::complete(), Ok(DriverOutcome::complete()))
                    => Ok(DriverOutcome::complete()),
            }
            "the secure boot write fails" {
                (job(), Err(refused())) => Ok(job()),
                (DriverOutcome::complete(), Err(refused())) => Err(refused()),
            }
        );
    }

    #[test]
    fn only_vendor_jobs_are_waited_on() {
        let job = || VendorJobId::new("JID_42".to_string()).expect("nonempty");
        let task = || OperationReference::RedfishTask {
            uri: "/redfish/v1/TaskService/Tasks/1".to_string().into(),
            retry_after_seconds: None,
            task: None,
        };
        value_scenarios!(run = |outcome: DriverOutcome| vendor_job_id(&outcome);
            "no vendor job" {
                DriverOutcome::complete() => None,
                DriverOutcome::accepted(task()) => None,
            }
            "a vendor job among other work" {
                DriverOutcome::accepted(task()).merge(DriverOutcome::accepted(idrac_job(job())))
                    => Some(job()),
            }
        );
    }

    /// A DPU's settings from a BIOS whose differing attributes report `actual`.
    fn reporting(actual: Vec<Option<Value>>) -> DpuSettings {
        let differences: Vec<_> = actual
            .into_iter()
            .map(|actual| BiosDiff {
                key: "HostPrivilegeLevel".to_string(),
                expected: json!("Restricted"),
                actual,
            })
            .collect();
        DpuSettings::from(&BiosStatus {
            is_applied: differences.is_empty(),
            differences,
        })
    }

    #[test]
    fn dpu_settings_follow_what_the_bios_reports() {
        value_scenarios!(reporting:
            "every setting in effect" {
                vec![] => DpuSettings::InEffect,
            }
            "a reported setting differs" {
                vec![Some(json!("Privileged"))] => DpuSettings::Pending,
                vec![Some(json!("Privileged")), None] => DpuSettings::Pending,
            }
            "no setting reported" {
                vec![None, None] => DpuSettings::Unreported,
            }
        );
    }
}
