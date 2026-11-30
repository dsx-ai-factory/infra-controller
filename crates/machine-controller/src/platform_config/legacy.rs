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

//! The platform settings through libredfish's `machine_setup` and
//! `set_boot_order_dpu_first`, and the choice between it and the drivers by
//! the site's `bmc_backend`.

use std::collections::BTreeMap;

use bmc_backend::{idrac_outcome, platform_error};
use bmc_platform::{BiosSettings, DriverOutcome, ManagerSettings, PlatformError, PlatformIdentity};
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::dpu_bios::is_dpu_bios_attributes_not_ready;
use libredfish::{BiosProfileVendor, Redfish, RedfishError};
use model::machine::bios_settings::{BiosAttributes, bios_value_matches};
use serde_json::Value;

use super::DpuSettings;
use crate::config::MachineStateHandlerSiteConfig;

/// See [`super::apply`].
pub(super) async fn apply(
    client: &dyn Redfish,
    site_config: &MachineStateHandlerSiteConfig,
    bios_profiles: &BiosProfileVendor,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
) -> Result<DriverOutcome, PlatformError> {
    call_machine_setup_and_handle_no_dpu_error(
        client,
        boot_interface,
        expected_dpu_count,
        bios_profiles,
        site_config,
    )
    .await
    .map(idrac_outcome)
    .map_err(platform_error)
}

/// See [`super::configure_boot_order`].
pub(super) async fn configure_boot_order(
    client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
) -> Result<DriverOutcome, PlatformError> {
    set_boot_order_dpu_first_and_handle_no_dpu_error(client, boot_interface, expected_dpu_count)
        .await
        .map(idrac_outcome)
        .map_err(platform_error)
}

/// See [`super::boot_order_in_effect`].
pub(super) async fn boot_order_in_effect(
    client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
) -> Result<bool, PlatformError> {
    boot_interface
        .run(|bi| client.is_boot_order_setup(bi))
        .await
        .map_err(platform_error)
}

/// Call [`Redfish::machine_setup`], but ignore any [`RedfishError::NoDpu`] if we expect there to
/// be no DPUs on the host. Returns `Ok(Some(job_id))` when the vendor (e.g. Dell) creates a BIOS
/// config job that must complete before configuring boot order; `Ok(None)` when no job to wait for.
async fn call_machine_setup_and_handle_no_dpu_error(
    redfish_client: &dyn Redfish,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
    bios_profiles: &BiosProfileVendor,
    site_config: &MachineStateHandlerSiteConfig,
) -> Result<Option<String>, RedfishError> {
    let setup_result = match boot_interface {
        Some(target) => {
            target
                .run(|bi| {
                    redfish_client.machine_setup(
                        Some(bi),
                        bios_profiles,
                        site_config.selected_profile,
                        &site_config.oem_manager_profiles,
                    )
                })
                .await
        }
        None => {
            redfish_client
                .machine_setup(
                    None,
                    bios_profiles,
                    site_config.selected_profile,
                    &site_config.oem_manager_profiles,
                )
                .await
        }
    };
    handle_no_dpu_error(setup_result, expected_dpu_count, "machine_setup")
}

async fn set_boot_order_dpu_first_and_handle_no_dpu_error(
    redfish_client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
) -> Result<Option<String>, RedfishError> {
    let setup_result = boot_interface
        .run(|bi| redfish_client.set_boot_order_dpu_first(bi))
        .await;
    handle_no_dpu_error(setup_result, expected_dpu_count, "set_boot_order_dpu_first")
}

/// Treat `Err(RedfishError::NoDpu)` as `Ok(None)` *only* when the host is
/// declared zero-DPU (`expected_dpu_count == 0`). Other error variants and
/// successful results pass through untouched. The host DPU policy gate in
/// site-explorer is what guarantees `expected_dpu_count == 0` actually
/// means the host carries no managed DPU -- either `Ignore` or `Nic`.
/// Neither has a DPU to answer Redfish, so a `NoDpu` error is expected, not a
/// fault.
fn handle_no_dpu_error(
    result: Result<Option<String>, RedfishError>,
    expected_dpu_count: usize,
    operation: &'static str,
) -> Result<Option<String>, RedfishError> {
    match (result, expected_dpu_count) {
        (Err(RedfishError::NoDpu), 0) => {
            tracing::info!(
                operation,
                "redfish operation failed with NoDpu on a zero-DPU host; treating as Ok"
            );
            Ok(None)
        }
        (other, _) => other,
    }
}

/// See [`super::in_effect`].
pub(super) async fn in_effect(
    client: &dyn Redfish,
    boot_interface: Option<&BootInterfaceTarget>,
) -> Result<bool, PlatformError> {
    match boot_interface {
        Some(target) => target.run(|bi| client.is_bios_setup(Some(bi))).await,
        None => client.is_bios_setup(None).await,
    }
    .map_err(platform_error)
}

pub(super) async fn bios_settings_in_effect(
    client: &dyn Redfish,
    bios_settings: &BiosAttributes,
) -> Result<bool, PlatformError> {
    if bios_settings.is_empty() {
        return Ok(true);
    }
    let vendor = client
        .get_service_root()
        .await
        .map_err(platform_error)?
        .vendor();
    if !vendor.is_some_and(super::libredfish_applies_bios) {
        return Ok(true);
    }
    let bios = client.bios().await.map_err(platform_error)?;
    let current =
        libredfish::jsonmap::get_object(&bios, "Attributes", "Bios").map_err(platform_error)?;
    Ok(bios_settings.iter().all(|(name, desired)| {
        current
            .get(name)
            .is_none_or(|current| bios_value_matches(current, desired))
    }))
}

/// See [`super::boot_http_once`].
pub(super) async fn boot_http_once(client: &dyn Redfish) -> Result<(), PlatformError> {
    client
        .boot_once(libredfish::Boot::UefiHttp)
        .await
        .map_err(platform_error)
}

/// See [`super::dpu_settings`].
pub(super) async fn dpu_settings(client: &dyn Redfish) -> Result<DpuSettings, PlatformError> {
    match client.is_bios_setup(None).await {
        Ok(true) => Ok(DpuSettings::InEffect),
        Ok(false) => Ok(DpuSettings::Pending),
        Err(error) if is_dpu_bios_attributes_not_ready(&error) => Ok(DpuSettings::Unreported),
        Err(error) => Err(platform_error(error)),
    }
}

/// The BIOS and BMC manager profiles the site selected for the BMC with
/// `identity`: the ones configured for its service root vendor and system
/// model.
pub(super) fn profiles(
    site_config: &MachineStateHandlerSiteConfig,
    identity: &PlatformIdentity,
) -> (BiosSettings, ManagerSettings) {
    let selected = |profiles: &BiosProfileVendor| -> BTreeMap<String, Value> {
        let Some(vendor) = identity.service_root.vendor.as_deref() else {
            return BTreeMap::new();
        };
        let model = libredfish::model_coerce(
            identity
                .system
                .as_ref()
                .and_then(|system| system.model.as_deref())
                .unwrap_or_default(),
        );
        profiles
            .iter()
            .filter(|(key, _)| key.to_string().eq_ignore_ascii_case(vendor))
            .find_map(|(_, models)| models.get(&model))
            .and_then(|profiles| profiles.get(&site_config.selected_profile))
            .map(|attributes| attributes.clone().into_iter().collect())
            .unwrap_or_default()
    };
    (
        BiosSettings {
            attributes: selected(&site_config.bios_profiles),
        },
        ManagerSettings {
            attributes: selected(&site_config.oem_manager_profiles),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bmc_platform::{ServiceRootIdentity, SystemIdentity};
    use carbide_redfish::libredfish::test_support::{RedfishSim, RedfishSimAction};
    use carbide_redfish::libredfish::{RedfishAuth, RedfishClientPool};
    use carbide_secrets::credentials::{CredentialKey, CredentialType};
    use libredfish::BiosProfileType;
    use libredfish::model::service_root::RedfishVendor;
    use serde_json::json;

    use super::*;

    /// A profile applies to the BMCs whose service root vendor names its
    /// vendor key and whose system model, with spaces made underscores, names
    /// its model key.
    #[test]
    fn profiles_follow_the_configured_vendor_and_model() {
        let configured: BiosProfileVendor = HashMap::from([(
            RedfishVendor::Hpe,
            HashMap::from([(
                "Model_X".to_string(),
                HashMap::from([(
                    BiosProfileType::Performance,
                    HashMap::from([("Attribute".to_string(), json!("Value"))]),
                )]),
            )]),
        )]);
        let site_config = MachineStateHandlerSiteConfig {
            bios_profiles: configured.clone(),
            oem_manager_profiles: configured,
            ..MachineStateHandlerSiteConfig::test_default()
        };
        let identity = |vendor: &str, model: &str| PlatformIdentity {
            service_root: ServiceRootIdentity {
                vendor: Some(vendor.to_string()),
                ..Default::default()
            },
            system: Some(SystemIdentity {
                model: Some(model.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let profile = BTreeMap::from([("Attribute".to_string(), json!("Value"))]);

        for (scenario, identity, expected) in [
            (
                "the configured vendor and model",
                identity("HPE", "Model X"),
                profile,
            ),
            ("another model", identity("HPE", "Model Y"), BTreeMap::new()),
            (
                "another vendor",
                identity("Dell", "Model X"),
                BTreeMap::new(),
            ),
        ] {
            let (bios, manager) = profiles(&site_config, &identity);
            assert_eq!(bios.attributes, expected, "{scenario}");
            assert_eq!(manager.attributes, expected, "{scenario}");
        }
    }

    #[tokio::test]
    async fn bios_settings_in_effect_compares_only_what_the_bios_reports() {
        let settings =
            |value: Value| -> BiosAttributes { serde_json::from_value(value).expect("an object") };
        for (scenario, vendor, attributes, bios_settings, expected) in [
            ("no settings", "Dell", json!({"A": "Off"}), json!({}), true),
            (
                "matching values",
                "Dell",
                json!({"A": "On", "B": "3"}),
                json!({"A": "On", "B": 3}),
                true,
            ),
            (
                "a different value",
                "Lenovo",
                json!({"A": "Off"}),
                json!({"A": "On"}),
                false,
            ),
            (
                "an attribute the BIOS does not report",
                "Dell",
                json!({"A": "On"}),
                json!({"A": "On", "Missing": "X"}),
                true,
            ),
            (
                "a vendor libredfish does not configure",
                "HPE",
                json!({"A": "Off"}),
                json!({"A": "On"}),
                true,
            ),
        ] {
            let sim = RedfishSim::default();
            sim.set_service_root_vendor(Some(vendor.to_string()));
            sim.set_bios_attributes(HashMap::from([("Attributes".to_string(), attributes)]));
            let client = sim
                .create_client("bios-settings-host", None, RedfishAuth::Anonymous, None)
                .await
                .unwrap();
            assert_eq!(
                bios_settings_in_effect(client.as_ref(), &settings(bios_settings))
                    .await
                    .expect("the BIOS reads"),
                expected,
                "{scenario}"
            );
        }
    }

    #[test]
    fn handle_no_dpu_error_treats_as_ok_on_zero_dpu_host() {
        let result = handle_no_dpu_error(Err(RedfishError::NoDpu), 0, "machine_setup");
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn handle_no_dpu_error_surfaces_when_dpus_were_expected() {
        let result = handle_no_dpu_error(Err(RedfishError::NoDpu), 2, "machine_setup");
        assert!(matches!(result, Err(RedfishError::NoDpu)));
    }

    #[test]
    fn handle_no_dpu_error_passes_through_success() {
        let job_id = "bios-job-1".to_string();
        let result = handle_no_dpu_error(Ok(Some(job_id.clone())), 0, "machine_setup");
        assert!(matches!(result, Ok(Some(ref s)) if s == &job_id));

        let result = handle_no_dpu_error(Ok(None), 2, "machine_setup");
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn handle_no_dpu_error_does_not_touch_other_errors() {
        // Other error variants must surface, even on zero-DPU hosts -- we
        // only ignore the *specific* NoDpu signal.
        let result =
            handle_no_dpu_error(Err(RedfishError::Lockdown), 0, "set_boot_order_dpu_first");
        assert!(matches!(result, Err(RedfishError::Lockdown)));
    }

    /// Verify that `oem_manager_profiles` from the site config is forwarded to `machine_setup`.
    ///
    /// This test catches regressions where the argument gets dropped or replaced with an empty map.
    #[tokio::test]
    async fn test_oem_manager_profiles_passed_to_machine_setup() {
        let mut config = MachineStateHandlerSiteConfig::test_default();

        // Build an oem_manager_profiles map with a Dell R760 PSU Hot Spare setting.
        // This mirrors the fix for the Dell R760 PSU fan issue (nvbugs-5834644).
        config.oem_manager_profiles = HashMap::from([(
            RedfishVendor::Dell,
            HashMap::from([(
                "r760".to_string(),
                HashMap::from([(
                    BiosProfileType::Performance,
                    HashMap::from([(
                        "ServerPwr.1.PSRapidOn".to_string(),
                        serde_json::Value::String("Disabled".to_string()),
                    )]),
                )]),
            )]),
        )]);

        let sim = RedfishSim::default();
        let timepoint = sim.timepoint();
        let client = sim
            .create_client(
                "test-host",
                None,
                RedfishAuth::Key(CredentialKey::HostRedfish {
                    credential_type: CredentialType::SiteDefault,
                }),
                None,
            )
            .await
            .unwrap();

        let result = call_machine_setup_and_handle_no_dpu_error(
            client.as_ref(),
            None,
            1,
            &config.bios_profiles,
            &config,
        )
        .await;

        assert!(result.is_ok());

        let actions = sim.actions_since(&timepoint).all_hosts();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            RedfishSimAction::MachineSetup {
                bios_profiles: config.bios_profiles,
                oem_manager_profiles: config.oem_manager_profiles,
                boot_interface_mac: None,
            }
        );
    }
}
