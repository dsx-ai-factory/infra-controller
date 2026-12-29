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

//! Adapt platform configuration to the site's selected libredfish client.

use bmc_backend::{idrac_outcome, platform_error};
use bmc_platform::{DriverOutcome, IpAddressFamily, PlatformError};
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::dpu_bios::is_dpu_bios_attributes_not_ready;
use libredfish::model::service_root::RedfishVendor;
use libredfish::{BiosProfileVendor, HttpBootFamily, Redfish, RedfishError};

use super::DpuSettings;
use crate::config::{MachineStateHandlerSiteConfig, PlatformProfileType, PlatformProfiles};

/// Translate at the adapter boundary; the selected libredfish backend owns
/// its firmware support and returns `NotSupported` for an unimplemented family.
fn http_boot_family(family: IpAddressFamily) -> HttpBootFamily {
    match family {
        IpAddressFamily::Ipv4 => HttpBootFamily::Ipv4,
        IpAddressFamily::Ipv6 => HttpBootFamily::Ipv6,
    }
}

/// See [`super::apply`].
pub(super) async fn apply(
    client: &dyn Redfish,
    site_config: &MachineStateHandlerSiteConfig,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    let bios_profiles = libredfish_profiles(&site_config.bios_profiles);
    let manager_profiles = libredfish_profiles(&site_config.oem_manager_profiles);
    let selected_profile = libredfish_profile_type(site_config.selected_profile);
    let setup = |target| {
        client.machine_setup_for_http_boot(
            target,
            &bios_profiles,
            selected_profile,
            &manager_profiles,
            http_boot_family(family),
        )
    };
    let result = match boot_interface {
        Some(target) => target.run(|bi| setup(Some(bi))).await,
        None => setup(None).await,
    };
    handle_no_dpu_error(result, expected_dpu_count, "machine_setup")
        .map(idrac_outcome)
        .map_err(platform_error)
}

/// See [`super::configure_boot_order`].
pub(super) async fn configure_boot_order(
    client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    let result = boot_interface
        .run(|bi| client.set_http_boot_first(bi, http_boot_family(family)))
        .await;
    handle_no_dpu_error(result, expected_dpu_count, "set_boot_order_dpu_first")
        .map(idrac_outcome)
        .map_err(platform_error)
}

/// See [`super::boot_order_in_effect`].
pub(super) async fn boot_order_in_effect(
    client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
    family: IpAddressFamily,
) -> Result<bool, PlatformError> {
    boot_interface
        .run(|bi| client.is_http_boot_first(bi, http_boot_family(family)))
        .await
        .map_err(platform_error)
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
    family: IpAddressFamily,
) -> Result<bool, PlatformError> {
    let family = http_boot_family(family);
    match boot_interface {
        Some(target) => {
            target
                .run(|bi| client.is_bios_setup_for_http_boot(Some(bi), family))
                .await
        }
        None => client.is_bios_setup_for_http_boot(None, family).await,
    }
    .map_err(platform_error)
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

/// The only vendors whose profiles libredfish reads: its Dell and Lenovo
/// clients each look up their own vendor's entry.
const LIBREDFISH_PROFILE_VENDORS: [RedfishVendor; 2] = [RedfishVendor::Dell, RedfishVendor::Lenovo];

/// The `profiles` libredfish reads, keyed by its vendors. Vendor keys are
/// stored lowercase, so each matches libredfish's name in any case.
fn libredfish_profiles(profiles: &PlatformProfiles) -> BiosProfileVendor {
    LIBREDFISH_PROFILE_VENDORS
        .into_iter()
        .filter_map(|vendor| {
            let models = profiles.0.get(&vendor.to_string().to_ascii_lowercase())?;
            let models = models
                .iter()
                .map(|(model, by_type)| {
                    let by_type = by_type
                        .iter()
                        .map(|(profile_type, attributes)| {
                            (
                                libredfish_profile_type(*profile_type),
                                attributes.clone().into_iter().collect(),
                            )
                        })
                        .collect();
                    (model.clone(), by_type)
                })
                .collect();
            Some((vendor, models))
        })
        .collect()
}

fn libredfish_profile_type(profile_type: PlatformProfileType) -> libredfish::BiosProfileType {
    match profile_type {
        PlatformProfileType::Performance => libredfish::BiosProfileType::Performance,
        PlatformProfileType::PowerEfficiency => libredfish::BiosProfileType::PowerEfficiency,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use carbide_instrument::testing::MetricsCapture;
    use carbide_redfish::libredfish::test_support::{
        RedfishSim, RedfishSimAction, instrument_client,
    };
    use carbide_redfish::libredfish::{RedfishAuth, RedfishClientPool};
    use carbide_secrets::credentials::{CredentialKey, CredentialType};
    use libredfish::model::service_root::RedfishVendor;
    use libredfish::standard::RedfishStandard;
    use libredfish::{BiosProfileType, BootInterfaceRef, RedfishFuture};
    use model::machine_boot_interface::MachineBootInterface;
    use serde_json::json;

    use super::*;
    use crate::platform_config;

    async fn simulated_client(sim: &RedfishSim) -> Box<dyn libredfish::Redfish> {
        sim.create_client(
            "test-host",
            None,
            RedfishAuth::Key(CredentialKey::HostRedfish {
                credential_type: CredentialType::SiteDefault,
            }),
            None,
        )
        .await
        .unwrap()
    }

    /// Answers only the requested NIC and family; different jobs and
    /// readiness results distinguish BIOS setup from persistent boot order.
    struct HttpBootClient {
        target: MachineBootInterface,
        family: HttpBootFamily,
    }

    impl HttpBootClient {
        fn check_target(&self, target: Option<BootInterfaceRef<'_>>, family: HttpBootFamily) {
            assert_eq!(family, self.family);
            assert!(matches!(
                target,
                Some(BootInterfaceRef::Pair { mac_address, interface_id })
                    if mac_address == self.target.mac_address && interface_id == self.target.interface_id
            ));
        }
    }

    impl Redfish for HttpBootClient {
        fn std_redfish(&self) -> &RedfishStandard {
            unreachable!("family-aware operations must reach the selected client")
        }

        fn machine_setup_for_http_boot<'a>(
            &'a self,
            target: Option<BootInterfaceRef<'a>>,
            _bios_profiles: &'a BiosProfileVendor,
            _selected_profile: BiosProfileType,
            _manager_profiles: &'a BiosProfileVendor,
            family: HttpBootFamily,
        ) -> RedfishFuture<'a, Result<Option<String>, RedfishError>> {
            self.check_target(target, family);
            Box::pin(async { Ok(Some("bios-job".into())) })
        }

        fn is_bios_setup_for_http_boot<'a>(
            &'a self,
            target: Option<BootInterfaceRef<'a>>,
            family: HttpBootFamily,
        ) -> RedfishFuture<'a, Result<bool, RedfishError>> {
            self.check_target(target, family);
            Box::pin(async { Ok(false) })
        }

        fn set_http_boot_first<'a>(
            &'a self,
            target: BootInterfaceRef<'a>,
            family: HttpBootFamily,
        ) -> RedfishFuture<'a, Result<Option<String>, RedfishError>> {
            self.check_target(Some(target), family);
            Box::pin(async { Ok(Some("order-job".into())) })
        }

        fn is_http_boot_first<'a>(
            &'a self,
            target: BootInterfaceRef<'a>,
            family: HttpBootFamily,
        ) -> RedfishFuture<'a, Result<bool, RedfishError>> {
            self.check_target(Some(target), family);
            Box::pin(async { Ok(true) })
        }
    }

    /// Each controller operation must return its own result from the selected
    /// client and record it under the same metric label used before family selection.
    #[tokio::test]
    async fn http_boot_forwards_the_target_and_family_under_existing_operation_labels() {
        let config = MachineStateHandlerSiteConfig::test_default();
        let nic = MachineBootInterface {
            mac_address: "02:00:00:00:00:02".parse().unwrap(),
            interface_id: "NIC.2".into(),
        };
        let target = BootInterfaceTarget::Pair(nic.clone());

        // IPv4 keeps its existing metric series; an explicit IPv6 request
        // must reach the selected backend rather than the trait default.
        for (family, expected) in [
            (IpAddressFamily::Ipv4, HttpBootFamily::Ipv4),
            (IpAddressFamily::Ipv6, HttpBootFamily::Ipv6),
        ] {
            let metrics = MetricsCapture::owned();
            let client = instrument_client(
                Box::new(HttpBootClient {
                    target: nic.clone(),
                    family: expected,
                }),
                metrics.instrumentation().clone(),
            );
            let bmc = client.into();
            let check_operation = |operation| {
                assert_eq!(
                    metrics.histogram_count_delta(
                        "carbide_external_call_duration_milliseconds",
                        &[
                            ("backend", "redfish"),
                            ("operation", operation),
                            ("outcome", "ok")
                        ],
                    ),
                    1,
                    "{family:?}: {operation}",
                );
            };

            let bios = platform_config::apply(&bmc, &config, Some(&target), 0, family)
                .await
                .unwrap();
            assert_eq!(
                platform_config::vendor_job_id(&bios).unwrap().as_str(),
                "bios-job"
            );
            check_operation("machine_setup");
            assert!(
                !platform_config::in_effect(&bmc, &config, Some(&target), family)
                    .await
                    .unwrap()
            );
            check_operation("is_bios_setup");
            let order = platform_config::configure_boot_order(&bmc, &target, 0, family)
                .await
                .unwrap();
            assert_eq!(
                platform_config::vendor_job_id(&order).unwrap().as_str(),
                "order-job"
            );
            check_operation("set_boot_order_dpu_first");
            assert!(
                platform_config::boot_order_in_effect(&bmc, &target, family)
                    .await
                    .unwrap()
            );
            check_operation("is_boot_order_setup");
        }
    }

    /// The simulator inherits libredfish's default unsupported IPv6 response.
    /// A missing NIC or a declared zero-DPU host does not turn that response
    /// into successful setup, even when the existing IPv4 settings are ready.
    #[tokio::test]
    async fn ipv6_requests_do_not_use_legacy_ipv4_operations() {
        let sim = RedfishSim::default();
        let metrics = MetricsCapture::owned();
        let bmc = instrument_client(
            simulated_client(&sim).await,
            metrics.instrumentation().clone(),
        )
        .into();
        sim.set_is_bios_setup(true);
        sim.set_is_boot_order_setup(true);
        let config = MachineStateHandlerSiteConfig::test_default();
        let target = BootInterfaceTarget::MacOnly("02:00:00:00:00:01".parse().unwrap());
        let family = IpAddressFamily::Ipv6;
        let start = sim.timepoint();

        for (operation, result) in [
            (
                "machine_setup",
                platform_config::apply(&bmc, &config, None, 0, family)
                    .await
                    .map(drop),
            ),
            (
                "is_bios_setup",
                platform_config::in_effect(&bmc, &config, None, family)
                    .await
                    .map(drop),
            ),
            (
                "set_boot_order_dpu_first",
                platform_config::configure_boot_order(&bmc, &target, 0, family)
                    .await
                    .map(drop),
            ),
            (
                "is_boot_order_setup",
                platform_config::boot_order_in_effect(&bmc, &target, family)
                    .await
                    .map(drop),
            ),
        ] {
            assert!(
                matches!(result, Err(PlatformError::Unsupported)),
                "{operation}: {result:?}"
            );
            assert_eq!(
                metrics.histogram_count_delta(
                    "carbide_external_call_duration_milliseconds",
                    &[
                        ("backend", "redfish"),
                        ("operation", operation),
                        ("outcome", "unsupported")
                    ],
                ),
                1,
                "{operation}",
            );
        }
        assert!(sim.actions_since(&start).all_hosts().is_empty());
        assert!(sim.platform_actions().is_empty());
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

    /// Verify that `oem_manager_profiles` from the site config is forwarded to `machine_setup`,
    /// keyed by the libredfish vendor a site key names in any case; profiles for vendors
    /// libredfish does not read are left out.
    ///
    /// This test catches regressions where the argument gets dropped or replaced with an empty map.
    #[tokio::test]
    async fn test_oem_manager_profiles_passed_to_machine_setup() {
        let mut config = MachineStateHandlerSiteConfig::test_default();

        // Build an oem_manager_profiles map with a Dell R760 PSU Hot Spare setting.
        // This mirrors the fix for the Dell R760 PSU fan issue (nvbugs-5834644).
        let r760 = json!({"r760": {"performance": {"ServerPwr.1.PSRapidOn": "Disabled"}}});
        config.oem_manager_profiles =
            serde_json::from_value(json!({"DELL": r760, "Acme": r760})).unwrap();
        let expected: BiosProfileVendor = HashMap::from([(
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
        let bmc = simulated_client(&sim).await.into();

        let result = platform_config::apply(&bmc, &config, None, 1, IpAddressFamily::Ipv4).await;

        assert!(result.is_ok());

        let actions = sim.actions_since(&timepoint).all_hosts();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            RedfishSimAction::MachineSetup {
                oem_manager_profiles: expected,
                boot_interface_mac: None,
            }
        );
    }
}
