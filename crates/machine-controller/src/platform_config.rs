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

use bmc_backend::BackendBmc;
use bmc_platform::{
    BiosSettings, BiosStatus, BootInterfaceSelector, ConsoleState, DriverOutcome, IpAddressFamily,
    ManagerSettings, OperationReference, PlatformError, RshimState, SecureBootStatus, VendorJobId,
};
use bmc_runtime::ConnectedBmc;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::nv_redfish::RedfishBmc;
use nv_redfish::schema::computer_system::{BootSource, BootSourceOverrideEnabled, BootUpdate};
use nv_redfish::schema::secure_boot::SecureBootUpdate;

use crate::config::MachineStateHandlerSiteConfig;

mod legacy;

/// Returns the vendor job ID used to check whether a reset is needed.
/// Generic Redfish task references are not vendor job IDs.
pub fn vendor_job_id(outcome: &DriverOutcome) -> Option<VendorJobId> {
    outcome.references().find_map(|reference| match reference {
        OperationReference::VendorJob { job_id, .. } => Some(job_id.clone()),
        OperationReference::RedfishTask { .. } => None,
    })
}

/// The platform settings for one host.
struct PlatformConfig {
    family: IpAddressFamily,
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
        boot_interface: Option<&BootInterfaceTarget>,
        family: IpAddressFamily,
    ) -> Result<Self, PlatformError> {
        // Check the selected driver before writing manager or console settings
        // for a host whose requested boot family we cannot configure.
        if family == IpAddressFamily::Ipv6 && !bmc.bios()?.supports_ipv6_http_boot() {
            return Err(PlatformError::Unsupported);
        }
        let identity = bmc.endpoint().identity();
        let profile_type = site_config.selected_profile;
        Ok(Self {
            family,
            bios_profile: BiosSettings {
                attributes: site_config.bios_profiles.attributes(identity, profile_type),
            },
            manager_profile: ManagerSettings {
                attributes: site_config
                    .oem_manager_profiles
                    .attributes(identity, profile_type),
            },
            boot_interface: boot_interface.map(BootInterfaceSelector::from),
        })
    }

    /// IPv4 setup skips unsupported BIOS settings; an explicit IPv6 request
    /// requires the selected driver to apply and verify them.
    fn bios_result<T>(
        &self,
        result: Result<T, PlatformError>,
        optional: T,
    ) -> Result<T, PlatformError> {
        match self.family {
            IpAddressFamily::Ipv4 => unless_unsupported(result, optional),
            IpAddressFamily::Ipv6 => result,
        }
    }
}

/// Applies the host's commissioning settings with HTTP boot over `family`.
/// For an iDRAC BIOS job, the controller polls for `AwaitingReset`, restarts
/// if needed, then checks for completion. This call does not wait for the job.
///
/// Commissioning changes host-wide settings and can stage a TPM clear for the
/// next boot. A later failure does not undo settings already staged. Native
/// drivers attempt secure boot after the BIOS because a BIOS write can clear
/// queued work. If secure boot fails while BIOS work is pending, the call
/// returns the pending work and a later apply can retry secure boot.
///
/// libredfish delegates to the selected platform. Its `NoDpu` error is
/// ignored only when `expected_dpu_count` is zero. Through the native
/// drivers, IPv6 requires a selected BIOS driver that supports it; otherwise
/// setup returns [`PlatformError::Unsupported`] before writing platform settings.
/// To distinguish a disabled capability from a bound driver that lacks IPv6,
/// inspect the effective selection and deciding rule on that same connection.
pub async fn apply(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
    boot_interface: Option<&BootInterfaceTarget>,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::apply(
                client.as_ref(),
                site_config,
                boot_interface,
                expected_dpu_count,
                family,
            )
            .await
        }
        BackendBmc::Drivers(bmc) => {
            apply_through_drivers(bmc, site_config, boot_interface, family).await
        }
    }
}

/// [`apply`] through the native drivers. IPv4 skips unsupported BIOS settings;
/// IPv6 requires the selected BIOS driver to configure that boot family.
pub async fn apply_through_drivers(
    bmc: &ConnectedBmc<RedfishBmc>,
    site_config: &MachineStateHandlerSiteConfig,
    boot_interface: Option<&BootInterfaceTarget>,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    let config = PlatformConfig::new(site_config, bmc, boot_interface, family)?;
    let apply_settings = async {
        bmc.bmc_control()?
            .apply_settings(&config.manager_profile)
            .await
    };
    let setup_console = async { bmc.console()?.setup().await };
    let apply_bios = async {
        bmc.bios()?
            .apply_for_family(
                &config.bios_profile,
                config.boot_interface.as_ref(),
                config.family,
            )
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
    let bios = config.bios_result(apply_bios.await, DriverOutcome::complete())?;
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

/// Whether the platform settings, including BIOS setup for `family`, are in
/// effect. An unsupported IPv6 boot family is an error, not a readiness result.
pub(crate) async fn in_effect(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
    boot_interface: Option<&BootInterfaceTarget>,
    family: IpAddressFamily,
) -> Result<bool, PlatformError> {
    let bmc = match bmc {
        BackendBmc::Libredfish(client) => {
            return legacy::in_effect(client.as_ref(), boot_interface, family).await;
        }
        BackendBmc::Drivers(bmc) => bmc,
    };
    let config = PlatformConfig::new(site_config, bmc, boot_interface, family)?;
    let secure_boot_disabled =
        async { Ok(bmc.secure_boot()?.status().await? == SecureBootStatus::Disabled) };
    let settings_applied = async { Ok(bmc.bmc_control()?.settings_status().await?.is_applied) };
    let console_enabled =
        async { Ok(bmc.console()?.status().await?.state == ConsoleState::Enabled) };
    let bios_applied = async {
        Ok(bmc
            .bios()?
            .status_for_family(
                &config.bios_profile,
                config.boot_interface.as_ref(),
                config.family,
            )
            .await?
            .is_applied)
    };
    Ok(unless_unsupported(secure_boot_disabled.await, true)?
        && unless_unsupported(settings_applied.await, true)?
        && unless_unsupported(console_enabled.await, true)?
        && config.bios_result(bios_applied.await, true)?)
}

/// Requests that the host boot first from `boot_interface`'s HTTP option for
/// `family`. Both backends delegate to the selected platform; IPv4 keeps
/// its existing boot policy rather than guaranteeing a particular firmware
/// write. An iDRAC job in `AwaitingReset` needs a restart. If the job has
/// already completed, the controller skips the restart and verifies platform
/// settings before checking the boot order. A completed request is not proof
/// of the effective order: IPv4 iLO can report completion after refusing the
/// write. Read back the order before treating the host as ready.
/// Neither backend substitutes IPv4 for an unsupported IPv6 request.
/// See [`apply`] for libredfish's `expected_dpu_count` policy.
pub async fn configure_boot_order(
    bmc: &BackendBmc,
    boot_interface: &BootInterfaceTarget,
    expected_dpu_count: usize,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::configure_boot_order(
                client.as_ref(),
                boot_interface,
                expected_dpu_count,
                family,
            )
            .await
        }
        BackendBmc::Drivers(bmc) => {
            configure_boot_order_through_drivers(bmc, boot_interface, family).await
        }
    }
}

/// [`configure_boot_order`] through the selected native driver. An unsupported
/// boot family does not fall back to the IPv4 boot order.
pub async fn configure_boot_order_through_drivers(
    bmc: &ConnectedBmc<RedfishBmc>,
    boot_interface: &BootInterfaceTarget,
    family: IpAddressFamily,
) -> Result<DriverOutcome, PlatformError> {
    bmc.boot_order()?
        .configure_for_family(&BootInterfaceSelector::from(boot_interface), family)
        .await
}

/// Reads back the platform's boot-order policy for `boot_interface` and
/// `family`, including any disk and other-NIC conditions it manages.
/// Unsupported boot order is an error, not a configured host.
pub(crate) async fn boot_order_in_effect(
    bmc: &BackendBmc,
    boot_interface: &BootInterfaceTarget,
    family: IpAddressFamily,
) -> Result<bool, PlatformError> {
    match bmc {
        BackendBmc::Libredfish(client) => {
            legacy::boot_order_in_effect(client.as_ref(), boot_interface, family).await
        }
        BackendBmc::Drivers(bmc) => Ok(bmc
            .boot_order()?
            .status_for_family(&BootInterfaceSelector::from(boot_interface), family)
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
            return legacy::apply(client.as_ref(), site_config, None, 1, IpAddressFamily::Ipv4)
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
    use std::sync::{Arc, Mutex};

    use axum::extract::Request;
    use axum::http::Method;
    use axum::middleware;
    use bmc_backend::{idrac_job, redfish_task};
    use bmc_drivers::{
        CapabilitySelection, CatalogError, Rule, SelectedDrivers, rules_with_overrides,
    };
    use bmc_mock::HardwareType;
    use bmc_mock::test_support::host_router_with_auth;
    use bmc_platform::{
        Bios, BiosDiff, BootOrder, BootOrderStatus, Capability, IdentityMatcher, OpCx,
    };
    use carbide_test_support::value_scenarios;
    use model::site_explorer::{ComputerSystem, EndpointExplorationReport, ServiceRoot};
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{
        MOCK_BMC_PASSWORD, connect_drivers_mock, connect_drivers_mock_with_rules,
    };

    /// The report names the System that exposes the mock's BIOS and boot options.
    fn ilo_mock() -> (axum::Router, EndpointExplorationReport) {
        let (router, state) = host_router_with_auth(HardwareType::HpeProliantDl380aGen11);
        state
            .account_service_state
            .change_factory_default_password(MOCK_BMC_PASSWORD);
        let report = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("HPE".to_string()),
                ..Default::default()
            }),
            systems: vec![ComputerSystem {
                id: "1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        (router, report)
    }

    /// An unsupported boot family must fail before any Redfish request.
    /// IPv4 reaches the BIOS resource during console setup on this fixture.
    #[tokio::test]
    async fn unsupported_boot_family_stops_before_platform_requests() {
        let (router, report) = ilo_mock();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let router = router.layer(middleware::map_request(move |request: Request| {
            observed
                .lock()
                .unwrap()
                .push((request.method().clone(), request.uri().path().to_string()));
            async move { request }
        }));
        let (_server, bmc) = connect_drivers_mock("unsupported-boot-family", router, report).await;
        let BackendBmc::Drivers(native) = &bmc else {
            panic!("expected native connection")
        };
        assert_eq!(
            native.endpoint().selection().rule_for(Capability::Bios),
            Some("hpe")
        );
        assert!(native.bios().is_ok() && native.boot_order().is_ok());
        let config = MachineStateHandlerSiteConfig::test_default();
        let target = BootInterfaceTarget::MacOnly("02:00:00:00:00:01".parse().unwrap());
        // The selected System exposes a BIOS resource. Without the family
        // check, console setup reads it before host BIOS setup rejects IPv6.
        requests.lock().unwrap().clear();
        let ipv4 = apply(&bmc, &config, Some(&target), 1, IpAddressFamily::Ipv4).await;
        let ipv4_requests = std::mem::take(&mut *requests.lock().unwrap());
        assert!(
            ipv4_requests.iter().any(|(method, path)| method == Method::GET && path == "/redfish/v1/Systems/1/Bios"),
            "IPv4 setup did not reach BIOS: {ipv4:?}, {ipv4_requests:?}",
        );

        let family = IpAddressFamily::Ipv6;
        assert_eq!(
            apply(&bmc, &config, Some(&target), 1, family).await,
            Err(PlatformError::Unsupported)
        );
        assert_eq!(
            in_effect(&bmc, &config, Some(&target), family).await,
            Err(PlatformError::Unsupported)
        );
        assert_eq!(
            configure_boot_order(&bmc, &target, 1, family).await,
            Err(PlatformError::Unsupported)
        );
        assert_eq!(
            boot_order_in_effect(&bmc, &target, family).await,
            Err(PlatformError::Unsupported)
        );
        let ipv6_requests = requests.lock().unwrap();
        assert!(
            ipv6_requests.is_empty(),
            "unexpected IPv6 requests: {ipv6_requests:?}"
        );
    }

    /// The operation error doesn't say who disabled a capability. The same
    /// connection exposes the deciding rule, unlike a bound iLO driver
    /// rejecting an IPv6 request.
    #[tokio::test]
    async fn site_disabled_boot_drivers_retain_the_deciding_rule() {
        let site = Rule::new("site-no-boot", [IdentityMatcher::vendor("HPE")])
            .unsupported([Capability::Bios, Capability::BootOrder]);
        let (router, report) = ilo_mock();
        let (_server, backend) = connect_drivers_mock_with_rules(
            "site-no-boot",
            router,
            report,
            rules_with_overrides([site]).unwrap(),
        )
        .await;
        let BackendBmc::Drivers(bmc) = &backend else {
            panic!("expected native connection")
        };
        for (capability, binding) in [
            (Capability::Bios, bmc.bios().map(drop)),
            (Capability::BootOrder, bmc.boot_order().map(drop)),
        ] {
            let selected = bmc.endpoint().selection();
            assert_eq!(selected.rule_for(capability), Some("site-no-boot"));
            assert_eq!(
                selected.drivers.get(capability),
                &CapabilitySelection::Unsupported
            );
            assert_eq!(binding, Err(CatalogError::Unsupported { capability }));
        }

        let config = MachineStateHandlerSiteConfig::test_default();
        let target = BootInterfaceTarget::MacOnly("02:00:00:00:00:01".parse().unwrap());
        assert_eq!(
            apply(&backend, &config, Some(&target), 1, IpAddressFamily::Ipv6).await,
            Err(PlatformError::Unsupported)
        );
        assert_eq!(
            configure_boot_order(&backend, &target, 1, IpAddressFamily::Ipv6).await,
            Err(PlatformError::Unsupported)
        );
    }

    /// Serves a single boot NIC. The BIOS advertises IPv6, but still rejects
    /// an individual request when no matching NIC was supplied.
    struct SelectedBootDriver;

    impl SelectedBootDriver {
        fn target() -> BootInterfaceTarget {
            BootInterfaceTarget::MacOnly("02:00:00:00:00:01".parse().unwrap())
        }

        fn check_target(nic: Option<&BootInterfaceSelector>) -> Result<(), PlatformError> {
            if nic == Some(&BootInterfaceSelector::from(&Self::target())) {
                Ok(())
            } else {
                Err(PlatformError::Unsupported)
            }
        }
    }

    #[async_trait::async_trait]
    impl Bios<RedfishBmc> for SelectedBootDriver {
        fn standard(&self) -> &dyn Bios<RedfishBmc> {
            unreachable!("the controller must use the family-specific BIOS operation")
        }

        fn supports_ipv6_http_boot(&self) -> bool {
            true
        }

        async fn apply_for_family(
            &self,
            _: &OpCx<'_, RedfishBmc>,
            _: &BiosSettings,
            nic: Option<&BootInterfaceSelector>,
            family: IpAddressFamily,
        ) -> Result<DriverOutcome, PlatformError> {
            Self::check_target(nic)?;
            let task = match family {
                IpAddressFamily::Ipv4 => "bios-v4",
                IpAddressFamily::Ipv6 => "bios-v6",
            };
            Ok(DriverOutcome::accepted(redfish_task(task)))
        }

        async fn status_for_family(
            &self,
            _: &OpCx<'_, RedfishBmc>,
            _: &BiosSettings,
            nic: Option<&BootInterfaceSelector>,
            family: IpAddressFamily,
        ) -> Result<BiosStatus, PlatformError> {
            Self::check_target(nic)?;
            assert_eq!(family, IpAddressFamily::Ipv6);
            Ok(BiosStatus {
                is_applied: true,
                differences: vec![],
            })
        }
    }

    #[async_trait::async_trait]
    impl BootOrder<RedfishBmc> for SelectedBootDriver {
        fn standard(&self) -> &dyn BootOrder<RedfishBmc> {
            unreachable!("the controller must use the family-specific boot order")
        }

        async fn configure_for_family(
            &self,
            _: &OpCx<'_, RedfishBmc>,
            nic: &BootInterfaceSelector,
            family: IpAddressFamily,
        ) -> Result<DriverOutcome, PlatformError> {
            Self::check_target(Some(nic))?;
            assert_eq!(family, IpAddressFamily::Ipv6);
            Ok(DriverOutcome::accepted(redfish_task("boot-order-v6")))
        }

        async fn status_for_family(
            &self,
            _: &OpCx<'_, RedfishBmc>,
            nic: &BootInterfaceSelector,
            family: IpAddressFamily,
        ) -> Result<BootOrderStatus, PlatformError> {
            Self::check_target(Some(nic))?;
            Ok(BootOrderStatus {
                boot_interface_first: family == IpAddressFamily::Ipv6,
                disk_enabled: None,
                other_network_options_disabled: None,
            })
        }
    }

    /// Opting in admits the request; the driver must still see its family and
    /// target, and its results must reach the caller without an IPv4 fallback.
    #[tokio::test]
    async fn selected_boot_driver_receives_family_and_target() {
        let (router, report) = ilo_mock();
        let (_server, backend) = connect_drivers_mock("selected-boot-family", router, report).await;
        let BackendBmc::Drivers(native) = backend else {
            panic!("expected native test connection")
        };
        let drivers = SelectedDrivers::unsupported()
            .with_bios(&SelectedBootDriver)
            .with_boot_order(&SelectedBootDriver);
        let bmc = BackendBmc::from((*native).with_drivers(drivers));
        let config = MachineStateHandlerSiteConfig::test_default();
        let target = SelectedBootDriver::target();
        let v6 = IpAddressFamily::Ipv6;

        for (family, task) in [(IpAddressFamily::Ipv4, "bios-v4"), (v6, "bios-v6")] {
            assert_eq!(
                apply(&bmc, &config, Some(&target), 1, family).await,
                Ok(DriverOutcome::accepted(redfish_task(task)))
            );
        }
        assert_eq!(in_effect(&bmc, &config, Some(&target), v6).await, Ok(true));
        assert_eq!(
            configure_boot_order(&bmc, &target, 1, v6).await,
            Ok(DriverOutcome::accepted(redfish_task("boot-order-v6")))
        );
        assert_eq!(boot_order_in_effect(&bmc, &target, v6).await, Ok(true));

        // The same driver rejects a missing NIC for both families. Only the
        // IPv4 commissioning policy treats that unsupported BIOS step as optional.
        let v4 = IpAddressFamily::Ipv4;
        assert_eq!(
            apply(&bmc, &config, None, 1, v4).await,
            Ok(DriverOutcome::complete())
        );
        assert_eq!(in_effect(&bmc, &config, None, v4).await, Ok(true));
        assert_eq!(
            apply(&bmc, &config, None, 1, v6).await,
            Err(PlatformError::Unsupported)
        );
        assert_eq!(
            in_effect(&bmc, &config, None, v6).await,
            Err(PlatformError::Unsupported)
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
