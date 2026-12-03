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
use bmc_platform::{
    BiosSettings, DriverOutcome, IpAddressFamily, ManagerSettings, PlatformError, PlatformIdentity,
};
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::dpu_bios::is_dpu_bios_attributes_not_ready;
use libredfish::{BiosProfileVendor, HttpBootFamily, Redfish, RedfishError};
use serde_json::Value;

use super::DpuSettings;
use crate::config::MachineStateHandlerSiteConfig;

/// See [`super::apply`].
pub(super) async fn apply(
    client: &dyn Redfish,
    site_config: &MachineStateHandlerSiteConfig,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    if family == IpAddressFamily::Ipv6 {
        // HPE setup stages console and TPM settings before reading active BIOS.
        // Check both BIOS resources before entering that mutating sequence.
        client
            .bios()
            .await
            .map_err(|error| PlatformError::NotSent {
                source: Box::new(bios_error(family, error)),
            })?;
        client
            .pending()
            .await
            .map_err(|error| PlatformError::NotSent {
                source: Box::new(bios_error(family, error)),
            })?;
    }
    call_machine_setup_and_handle_no_dpu_error(
        client,
        boot_interface,
        expected_dpu_count,
        site_config,
        family,
    )
    .await
    .map(idrac_outcome)
    .map_err(|error| bios_error(family, error))
}

/// Classify only a missing BIOS resource; an unrelated SecureBoot or manager
/// 404 must retain its own failure and recovery semantics.
fn bios_error(family: IpAddressFamily, error: RedfishError) -> PlatformError {
    if family == IpAddressFamily::Ipv6
        && let RedfishError::HTTPErrorCode {
            status_code, url, ..
        } = &error
        && status_code.as_u16() == 404
    {
        let path = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .trim_end_matches('/');
        let mut segments = path.rsplit('/');
        let resource = segments.next().unwrap_or_default();
        if resource.eq_ignore_ascii_case("bios")
            || (resource.eq_ignore_ascii_case("settings")
                && segments
                    .next()
                    .is_some_and(|parent| parent.eq_ignore_ascii_case("bios")))
        {
            return PlatformError::NotReady {
                message: "iLO has not exposed the BIOS resource required for IPv6 HTTP boot".into(),
            };
        }
    }
    platform_error(error)
}

/// See [`super::configure_boot_order`].
pub(super) async fn configure_boot_order(
    client: &dyn Redfish,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    set_boot_order_dpu_first_and_handle_no_dpu_error(
        client,
        boot_interface,
        expected_dpu_count,
        family,
    )
    .await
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
        .run(|bi| match family {
            IpAddressFamily::Ipv4 => client.is_boot_order_setup(bi),
            IpAddressFamily::Ipv6 => client.is_http_boot_first(bi, HttpBootFamily::Ipv6),
        })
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
    site_config: &MachineStateHandlerSiteConfig,
    family: IpAddressFamily,
) -> Result<Option<String>, RedfishError> {
    let setup_result = match boot_interface {
        Some(target) => {
            target
                .run(|bi| {
                    // Use the existing operation on IPv4 so dashboards keep
                    // counting it under the same Redfish operation name.
                    if family == IpAddressFamily::Ipv4 {
                        return redfish_client.machine_setup(
                            Some(bi),
                            &site_config.bios_profiles,
                            site_config.selected_profile,
                            &site_config.oem_manager_profiles,
                        );
                    }
                    redfish_client.machine_setup_for_http_boot(
                        Some(bi),
                        &site_config.bios_profiles,
                        site_config.selected_profile,
                        &site_config.oem_manager_profiles,
                        HttpBootFamily::Ipv6,
                    )
                })
                .await
        }
        None => {
            redfish_client
                .machine_setup(
                    None,
                    &site_config.bios_profiles,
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
    family: IpAddressFamily,
) -> Result<Option<String>, RedfishError> {
    let setup_result = boot_interface
        .run(|bi| match family {
            IpAddressFamily::Ipv4 => redfish_client.set_boot_order_dpu_first(bi),
            IpAddressFamily::Ipv6 => redfish_client.set_http_boot_first(bi, HttpBootFamily::Ipv6),
        })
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
    family: IpAddressFamily,
) -> Result<bool, PlatformError> {
    match boot_interface {
        Some(target) => {
            target
                .run(|bi| match family {
                    IpAddressFamily::Ipv4 => client.is_bios_setup(Some(bi)),
                    IpAddressFamily::Ipv6 => {
                        client.is_bios_setup_for_http_boot(Some(bi), HttpBootFamily::Ipv6)
                    }
                })
                .await
        }
        None => client.is_bios_setup(None).await,
    }
    .map_err(|error| bios_error(family, error))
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

    /// Only IPv6 BIOS resource absence waits for firmware. Other resources and
    /// IPv4 keep their existing error classification and recovery behavior.
    #[test]
    fn missing_bios_classification_is_resource_and_family_specific() {
        for (family, path, retryable) in [
            // Active BIOS can appear after its link during POST.
            (IpAddressFamily::Ipv6, "/redfish/v1/Systems/1/Bios", true),
            // The pending settings resource has the same availability boundary.
            (
                IpAddressFamily::Ipv6,
                "/redfish/v1/Systems/1/Bios/settings/?private=value",
                true,
            ),
            // A different resource's 404 is not a missing BIOS.
            (
                IpAddressFamily::Ipv6,
                "/redfish/v1/Systems/1/SecureBoot",
                false,
            ),
            // IPv4 recovery remains compatible with the previous adapter.
            (IpAddressFamily::Ipv4, "/redfish/v1/Systems/1/Bios", false),
        ] {
            let classified = bios_error(
                family,
                RedfishError::HTTPErrorCode {
                    url: format!("https://bmc.example{path}"),
                    status_code: axum::http::StatusCode::NOT_FOUND,
                    response_body: "synthetic-boot-secret".into(),
                },
            );
            if retryable {
                assert!(
                    matches!(classified, PlatformError::NotReady { .. }),
                    "{path}: {classified}"
                );
                assert!(!classified.to_string().contains("synthetic-boot-secret"));
            } else {
                assert!(
                    matches!(classified, PlatformError::Bmc { status: 404, .. }),
                    "{path}: {classified}"
                );
            }
        }
    }

    /// The legacy controller must actually ask the released HPE backend for
    /// IPv6. A successful PATCH alone does not prove which reference was moved.
    #[tokio::test]
    async fn hpe_ipv6_boot_dispatch_changes_the_mock_firmware_order() {
        use axum::http::{HeaderValue, Method, StatusCode, header};
        use axum::response::IntoResponse;
        use bmc_mock::injection::{Action, Rule, Selector};
        use bmc_mock::test_support::{host_router_with_auth, serve_https};

        let (router, state) = host_router_with_auth(bmc_mock::HardwareType::HpeProliantDl380aGen11);
        // The released writer requires the System's HTTP revision. This fixture
        // has one writer; reject a PATCH that does not use the advertised tag.
        let router = router.layer(axum::middleware::from_fn(
            |request: axum::extract::Request, next: axum::middleware::Next| async move {
                let system = request.uri().path().trim_end_matches('/') == "/redfish/v1/Systems/1";
                let revision = HeaderValue::from_static("\"boot-dispatch-1\"");
                if system
                    && request.method() == Method::PATCH
                    && request.headers().get(header::IF_MATCH) != Some(&revision)
                {
                    return StatusCode::PRECONDITION_FAILED.into_response();
                }
                let read_system = system && request.method() == Method::GET;
                let mut response = next.run(request).await;
                if read_system {
                    response.headers_mut().insert(header::ETAG, revision);
                }
                response
            },
        ));
        state
            .account_service_state
            .change_factory_default_password("test-password");
        let (_server, url) = serve_https("hpe-ipv6-boot-dispatch", router);
        let pool = libredfish::RedfishClientPool::builder()
            .danger_accept_invalid_certs()
            .build()
            .expect("mock TLS client");
        let client = pool
            .create_client_with_vendor(
                libredfish::Endpoint {
                    host: "127.0.0.1".into(),
                    port: url.port(),
                    user: Some(bmc_mock::DUMMY_FACTORY_USERNAME.into()),
                    password: Some("test-password".into()),
                },
                RedfishVendor::Hpe,
                Vec::new(),
            )
            .await
            .expect("connect to HPE mock");
        let nic = BootInterfaceTarget::MacOnly("02:00:00:00:71:73".parse().expect("fixture MAC"));
        let host_order = client
            .get_system()
            .await
            .expect("initial persistent order")
            .boot
            .boot_order;
        let mut expected = host_order.clone();
        let (first, next) = (&host_order[0], &host_order[1]);
        for (reference, family) in [(first, "IPv4(0.0.0.0)"), (next, "IPv6(::)")] {
            // Keep both plausible entries on the same port, with a typed
            // MAC and explicit HTTP URI on each; only family distinguishes them.
            let path = format!("/redfish/v1/Systems/1/BootOptions/{reference}");
            state.injection.upsert(Rule {
                id: path.clone().into(),
                selector: Selector::OdataId(path),
                action: Action::JsonMerge(
                    json!({"BootOptionReference": reference, "BootOptionEnabled": true,
                    "UefiDevicePath": format!("MAC(020000007173,0x1)/{family}/Uri()")}),
                ),
                remaining: None,
            });
        }
        assert!(
            !boot_order_in_effect(client.as_ref(), &nic, IpAddressFamily::Ipv6)
                .await
                .expect("initial status")
        );
        configure_boot_order(client.as_ref(), &nic, 1, IpAddressFamily::Ipv6)
            .await
            .expect("configure IPv6");
        expected.swap(0, 1);
        assert_eq!(
            client
                .get_system()
                .await
                .expect("fresh firmware read")
                .boot
                .boot_order,
            expected
        );
        assert!(
            boot_order_in_effect(client.as_ref(), &nic, IpAddressFamily::Ipv6)
                .await
                .expect("final status")
        );

        // The first collection member also matches, but only the second is in
        // persistent order. An unlisted duplicate must not mask the listed match.
        let collection = "/redfish/v1/Systems/1/BootOptions";
        for (path, value) in [
            (
                collection.to_string(),
                json!({"Members":[
                {"@odata.id":format!("{collection}/{first}")},
                {"@odata.id":format!("{collection}/{next}")}]}),
            ),
            (
                format!("{collection}/{first}"),
                json!({"BootOptionReference":first,
                "BootOptionEnabled":true,"UefiDevicePath":"MAC(020000007173,0x1)/IPv6(::)/Uri()"}),
            ),
            (
                "/redfish/v1/Systems/1".to_string(),
                json!({"Boot":{"BootOrder":[next]}}),
            ),
        ] {
            state.injection.upsert(Rule {
                id: path.clone().into(),
                selector: Selector::OdataId(path),
                action: Action::JsonMerge(value),
                remaining: None,
            });
        }
        assert!(
            boot_order_in_effect(client.as_ref(), &nic, IpAddressFamily::Ipv6)
                .await
                .expect("listed IPv6 entry is already first")
        );
        configure_boot_order(client.as_ref(), &nic, 1, IpAddressFamily::Ipv6)
            .await
            .expect("unlisted duplicate must not block configuration");
    }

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
            &config,
            IpAddressFamily::Ipv4,
        )
        .await;

        assert!(result.is_ok());

        let actions = sim.actions_since(&timepoint).all_hosts();
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0],
            RedfishSimAction::MachineSetup {
                oem_manager_profiles: config.oem_manager_profiles,
                boot_interface_mac: None,
            }
        );
    }
}
