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

//! Capability operations on a connected BMC.
//!
//! `bmc.power()?.set(ResetType::On)` runs the power driver selection chose
//! for this BMC; callers never see drivers or operation contexts.

use std::sync::Arc;
use std::time::SystemTime;

use bmc_drivers::CatalogError;
use bmc_platform::{
    Accounts, Attestation, Bios, BiosSettings, BiosStatus, BmcControl, BootController,
    BootInterfaceSelector, BootOrder, BootOrderStatus, BootProgress, Capability, ClassifyBmcError,
    Console, ConsoleSpec, ConsoleStatus, CurrentBootOrder, Dpu, DpuStatus, DriverOutcome,
    EvidenceProgress, Firmware, FirmwareUpload, HostPrivilegeLevel, ImageUpdate, IpAddressFamily,
    Lockdown, LockdownDesiredState, LockdownScope, LockdownStatus, ManagerSettings,
    ManagerSettingsStatus, NicMode, OperationReference, PlatformError, Power, RshimState,
    SecureBoot, SecureBootStatus, Storage, SuperNic, TimeStatus,
};
use nv_redfish::Bmc;
use nv_redfish::account::ManagerAccountCreate;
use nv_redfish::resource::{PowerState, ResetType};
use nv_redfish::schema::certificate::Certificate;
use nv_redfish::schema::component_integrity::ComponentIntegrity;
use nv_redfish::schema::computer_system::BootUpdate;
use nv_redfish::schema::manager_account::ManagerAccount;
use nv_redfish::schema::secure_boot::SecureBootUpdate;
use nv_redfish::schema::software_inventory::SoftwareInventory;
use serde_json::Value;

use crate::ConnectedBmc;
use crate::observe::{driver_unavailable, observe};

/// The driver selected for one capability of a connected BMC.
///
/// Each operation builds a fresh operation context, so it observes the BMC's
/// current state rather than resources an earlier operation resolved.
pub struct BoundDriver<'a, D: ?Sized + 'a, B: Bmc + 'static> {
    driver: &'a D,
    bmc: &'a ConnectedBmc<B>,
}

impl<B: Bmc + 'static> BoundDriver<'_, dyn Power<B>, B>
where
    B::Error: ClassifyBmcError,
{
    /// Whether this power request can reach the prepared IPMI transport.
    pub fn may_use_ipmi_restart(&self, action: ResetType) -> bool {
        self.driver
            .may_use_ipmi_restart(&self.bmc.operation_context(), action)
    }
}

impl<B: Bmc + 'static> BoundDriver<'_, dyn Console<B>, B>
where
    B::Error: ClassifyBmcError,
{
    /// See [`Console::spec`].
    pub fn spec(&self) -> Result<ConsoleSpec, PlatformError> {
        self.driver.spec()
    }
}

impl<B: Bmc + 'static> BoundDriver<'_, dyn Bios<B>, B> {
    /// Whether the selected BIOS driver implements IPv6 HTTP boot setup.
    pub fn supports_ipv6_http_boot(&self) -> bool {
        self.driver.supports_ipv6_http_boot()
    }
}

impl<B: Bmc + 'static> ConnectedBmc<B>
where
    B::Error: ClassifyBmcError,
{
    /// Binds `capability`'s selected driver, reporting why there is none.
    fn bind<'a, D: ?Sized>(
        &'a self,
        capability: Capability,
        driver: Result<&'a D, CatalogError>,
    ) -> Result<BoundDriver<'a, D, B>, CatalogError> {
        driver
            .map(|driver| BoundDriver { driver, bmc: self })
            .inspect_err(|error| {
                driver_unavailable(&self.instrumentation, self.endpoint(), capability, error)
            })
    }
}

/// Generates a capability's accessor on [`ConnectedBmc`] and its operations
/// on [`BoundDriver`]. `$capability` is the [`Capability`] wire name, and each
/// operation runs its driver method under [`observe`] as
/// `$capability.$method`. Use `#[operation(name)]` when another entry point
/// performs the same operation and should record under the existing name.
macro_rules! capability_operations {
    (@label $method:ident) => { stringify!($method) };
    (@label $method:ident, $operation:ident) => { stringify!($operation) };
    ($capability:ident: $trait:ident {
        $($(#[doc = $purpose:literal])? $(#[operation($operation:ident)])? fn $method:ident(&self $(, $arg:ident: $ty:ty)* $(,)?) -> $ok:ty $(=> [$($secret:expr),* $(,)?])?;)*
    }) => {
        impl<B: Bmc + 'static> ConnectedBmc<B>
        where
            B::Error: ClassifyBmcError,
        {
            #[doc = concat!("The [`", stringify!($trait), "`] driver selected for this BMC.")]
            pub fn $capability(&self) -> Result<BoundDriver<'_, dyn $trait<B>, B>, CatalogError> {
                self.bind(Capability::$trait, self.drivers().$capability())
            }
        }

        impl<B: Bmc + 'static> BoundDriver<'_, dyn $trait<B>, B>
        where
            B::Error: ClassifyBmcError,
        {
            $(
                $(#[doc = $purpose])?
                #[doc = concat!("See [`", stringify!($trait), "::", stringify!($method), "`].")]
                pub async fn $method(&self $(, $arg: $ty)*) -> Result<$ok, PlatformError> {
                    // Boxed so a caller's future holds a pointer rather than the
                    // driver's future: state handlers await many of these, and
                    // inlining them all grows each handler's stack frame.
                    Box::pin(async move {
                        let secrets: Vec<String> = vec![$($(String::from($secret)),*)?];
                        let cx = self.bmc.operation_context();
                        let result = observe(
                            &self.bmc.instrumentation,
                            self.bmc.endpoint(),
                            Some(Capability::$trait),
                            concat!(stringify!($capability), ".", capability_operations!(@label $method $(, $operation)?)),
                            self.driver.$method(&cx $(, $arg)*),
                        )
                        .await;
                        if secrets.is_empty() {
                            result
                        } else {
                            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
                            result.map_err(|error| {
                                error.map_messages(&mut |text| {
                                    carbide_utils::redfish::mask_all(text, refs.iter().copied())
                                })
                            })
                        }
                    })
                    .await
                }
            )*
        }

        #[cfg(test)]
        mod $capability {
            #[test]
            fn operation_labels_use_the_capability_wire_name() {
                assert_eq!(super::Capability::$trait.as_str(), stringify!($capability));
            }
        }
    };
}

capability_operations!(accounts: Accounts {
    fn list(&self) -> Vec<Arc<ManagerAccount>>;
    fn create(&self, request: ManagerAccountCreate) -> DriverOutcome => [request.password.as_str()];
    fn delete(&self, username: &str) -> DriverOutcome;
    fn change_password(&self, account_username: &str, password: &str) -> DriverOutcome => [password];
    fn change_username(&self, old_username: &str, new_username: &str) -> DriverOutcome;
    fn apply_default_policy(&self, account_username: &str, password: &str) -> DriverOutcome => [password];
});

capability_operations!(attestation: Attestation {
    fn components(&self) -> Vec<Arc<ComponentIntegrity>>;
    fn firmware_for_component(&self, component_id: &str) -> Arc<SoftwareInventory>;
    fn ca_certificate(&self, component_id: &str) -> Arc<Certificate>;
    fn request_evidence(&self, component_id: &str, nonce: &[u8]) -> EvidenceProgress;
    fn poll_evidence(&self, pending: &OperationReference) -> EvidenceProgress;
});

capability_operations!(bios: Bios {
    fn apply(
        &self,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
    ) -> DriverOutcome;
    fn status(
        &self,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
    ) -> BiosStatus;
    /// Applies provisioning BIOS settings for the requested boot family.
    #[operation(apply)]
    fn apply_for_family(
        &self,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> DriverOutcome;
    /// Checks the BIOS profile and boot NIC for the requested family.
    #[operation(status)]
    fn status_for_family(
        &self,
        profile: &BiosSettings,
        boot_interface: Option<&BootInterfaceSelector>,
        family: IpAddressFamily,
    ) -> BiosStatus;
    fn reset(&self) -> DriverOutcome;
    fn clear_pending(&self) -> DriverOutcome;
    fn clear_nvram(&self) -> DriverOutcome;
    fn change_uefi_password(&self, current_password: &str, new_password: &str) -> DriverOutcome => [current_password, new_password];
    fn clear_uefi_password(&self, current_password: &str) -> DriverOutcome => [current_password];
    fn clear_tpm(&self) -> DriverOutcome;
    fn infinite_boot_enabled(&self) -> Option<bool>;
    fn enable_infinite_boot(&self) -> DriverOutcome;
});

capability_operations!(bmc_control: BmcControl {
    fn reset(&self) -> DriverOutcome;
    fn reset_to_factory_defaults(&self) -> DriverOutcome;
    fn set_ntp_servers(&self, servers: &[String]) -> DriverOutcome;
    fn set_utc_timezone(&self) -> DriverOutcome;
    fn time_status(&self) -> TimeStatus;
    fn ipmi_over_lan_enabled(&self) -> bool;
    fn set_ipmi_over_lan(&self, enabled: bool) -> DriverOutcome;
    fn apply_settings(&self, profile: &ManagerSettings) -> DriverOutcome;
    fn settings_status(&self) -> ManagerSettingsStatus;
    fn host_management_network_access(&self) -> Option<bool>;
    fn set_host_management_network_access(&self, enabled: bool) -> DriverOutcome;
});

capability_operations!(boot_order: BootOrder {
    fn status(&self, boot_interface_selector: &BootInterfaceSelector) -> BootOrderStatus;
    /// Checks whether the specified NIC is first under the requested family's boot policy.
    #[operation(status)]
    fn status_for_family(&self, boot_interface_selector: &BootInterfaceSelector, family: IpAddressFamily) -> BootOrderStatus;
    fn current(&self) -> CurrentBootOrder;
    fn set_override(&self, override_setting: &BootUpdate) -> DriverOutcome;
    fn configure(&self, boot_interface_selector: &BootInterfaceSelector) -> DriverOutcome;
    /// Requests persistent boot order for the specified NIC and family.
    #[operation(configure)]
    fn configure_for_family(&self, boot_interface_selector: &BootInterfaceSelector, family: IpAddressFamily) -> DriverOutcome;
});

capability_operations!(console: Console {
    fn setup(&self) -> DriverOutcome;
    fn status(&self) -> ConsoleStatus;
});

capability_operations!(dpu: Dpu {
    fn status(&self) -> DpuStatus;
    fn set_nic_mode(&self, mode: NicMode) -> DriverOutcome;
    fn set_host_rshim(&self, state: RshimState) -> DriverOutcome;
    fn enable_bmc_rshim(&self) -> DriverOutcome;
    fn set_host_privilege_level(&self, level: HostPrivilegeLevel) -> DriverOutcome;
});

capability_operations!(firmware: Firmware {
    fn inventory(&self) -> Vec<Arc<SoftwareInventory>>;
    fn inventory_collection(&self) -> Value;
    fn inventory_member(&self, member: &str) -> Arc<SoftwareInventory>;
    fn multipart_update(&self, upload: FirmwareUpload) -> DriverOutcome;
    fn simple_update(&self, update: &ImageUpdate) -> DriverOutcome;
});

capability_operations!(lockdown: Lockdown {
    fn status(&self) -> LockdownStatus;
    fn set(&self, scope: LockdownScope, desired: LockdownDesiredState) -> DriverOutcome;
});

capability_operations!(power: Power {
    fn state(&self) -> Option<PowerState>;
    fn boot_progress(&self) -> Option<BootProgress>;
    fn ac_power_cycle_supported(&self) -> bool;
    fn set(&self, reset_type: ResetType) -> DriverOutcome;
    fn chassis_reset(&self, chassis_id: &str, reset_type: ResetType) -> DriverOutcome;
    fn restarted_since(&self, since: SystemTime) -> Option<SystemTime>;
});

capability_operations!(secure_boot: SecureBoot {
    fn status(&self) -> SecureBootStatus;
    fn set(&self, update: &SecureBootUpdate) -> DriverOutcome;
    fn has_platform_key(&self) -> bool;
    fn add_platform_key(&self, pem: &str) -> DriverOutcome;
});

capability_operations!(storage: Storage {
    fn boot_controller(&self) -> Option<BootController>;
    fn decommission_controller(&self, controller_id: &str) -> DriverOutcome;
    fn create_volume(&self, controller_id: &str, volume_name: &str) -> DriverOutcome;
});

capability_operations!(super_nic: SuperNic {
    fn east_west_control(&self, index: u8) -> Option<bool>;
    fn set_east_west_control(&self, index: u8, enabled: bool) -> DriverOutcome;
    fn mac_address(&self, index: u8) -> Option<String>;
});

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use bmc_drivers::{CapabilitySelection, Driver, DriverMap};
    use bmc_mock::injection::{Action, Rule, Selector};
    use bmc_mock::test_support::{TestBmc, wiwynn_gb200_bmc};
    use bmc_platform::{OpCx, PlatformIdentity, SystemIdentity};
    use carbide_instrument::testing::MetricsCapture;
    use mac_address::MacAddress;
    use serde_json::{Value, json};

    use super::*;
    use crate::BmcRef;
    use crate::test_support::{root_credential_key, selection};

    /// A driver implementing only the original BIOS operations. Both must
    /// receive the full site profile and both identifiers of the chosen NIC.
    struct Ipv4Bios {
        profile: BiosSettings,
        nic: BootInterfaceSelector,
    }

    #[async_trait::async_trait]
    impl Bios<TestBmc> for Ipv4Bios {
        fn standard(&self) -> &dyn Bios<TestBmc> {
            unreachable!("the IPv4 default must call the selected driver")
        }

        async fn apply(
            &self,
            _: &OpCx<'_, TestBmc>,
            profile: &BiosSettings,
            nic: Option<&BootInterfaceSelector>,
        ) -> Result<DriverOutcome, PlatformError> {
            assert_eq!((profile, nic), (&self.profile, Some(&self.nic)));
            Err(PlatformError::LockedDown)
        }

        async fn status(
            &self,
            _: &OpCx<'_, TestBmc>,
            profile: &BiosSettings,
            nic: Option<&BootInterfaceSelector>,
        ) -> Result<BiosStatus, PlatformError> {
            assert_eq!((profile, nic), (&self.profile, Some(&self.nic)));
            Err(PlatformError::NoContent)
        }
    }

    /// The distinct driver errors also prove neither family entry point
    /// produced a default success without calling its original operation.
    #[tokio::test]
    async fn ipv4_bios_defaults_forward_the_profile_and_paired_nic() {
        let mock = wiwynn_gb200_bmc().await;
        let identity = PlatformIdentity::default();
        let cx = OpCx::new(mock.bmc.as_ref(), mock.service_root.as_ref(), &identity);
        let bios = Ipv4Bios {
            profile: BiosSettings {
                attributes: [("ProcVirtualization".into(), json!("Enabled"))].into(),
            },
            nic: BootInterfaceSelector::Pair {
                mac_address: MacAddress::new([2, 0, 0, 0, 0, 7]),
                interface_id: "NIC.Slot.7-1-1".into(),
            },
        };
        let family = IpAddressFamily::Ipv4;
        assert_eq!(
            bios.apply_for_family(&cx, &bios.profile, Some(&bios.nic), family)
                .await,
            Err(PlatformError::LockedDown)
        );
        assert_eq!(
            bios.status_for_family(&cx, &bios.profile, Some(&bios.nic), family)
                .await,
            Err(PlatformError::NoContent)
        );
    }

    /// IPv4 keeps the original operation labels and promotes the selected
    /// HTTP option ahead of disk; an unsupported IPv6 request does no I/O.
    #[tokio::test]
    async fn boot_operations_keep_their_ipv4_labels_and_reject_unimplemented_ipv6() {
        const SYSTEM: &str = "/redfish/v1/Systems/System_0";
        const BIOS: &str = "/redfish/v1/Systems/System_0/Bios";
        let mock = wiwynn_gb200_bmc().await;
        let metrics = MetricsCapture::owned();
        let drivers = DriverMap::filled(CapabilitySelection::Standard)
            .with(
                Capability::Bios,
                CapabilitySelection::Driver(Driver::NvidiaGbx00Bios),
            )
            .with(
                Capability::BootOrder,
                CapabilitySelection::Driver(Driver::NvidiaGbx00BootOrder),
            );
        // The mock serves both reads and writes on Bios, but accepts persistent
        // order writes only on System/Settings. Advertise those write targets.
        for (path, patch) in [
            (
                BIOS,
                json!({"@Redfish.Settings": {"SettingsObject": {"@odata.id": BIOS}}}),
            ),
            (
                SYSTEM,
                json!({
                    "@Redfish.Settings": {"SettingsObject": {"@odata.id": format!("{SYSTEM}/Settings")}},
                    "Boot": {"BootOrder": ["Boot0020", "Boot0000"]}
                }),
            ),
            (
                "/redfish/v1/Systems/System_0/BootOptions/Boot0000",
                json!({
                    "UefiDevicePath": "MAC(02FFFFFFFFFE)/IPv4(0.0.0.0)/Uri()"
                }),
            ),
        ] {
            mock.state.injection.upsert(Rule {
                id: path.into(),
                selector: Selector::OdataId(path.into()),
                action: Action::JsonMerge(patch),
                remaining: None,
            });
        }
        let endpoint = BmcRef::new(
            "192.0.2.10:443".parse().expect("BMC address"),
            root_credential_key(MacAddress::new([2, 0, 0, 0, 0, 1])),
            PlatformIdentity {
                system: Some(SystemIdentity {
                    id: "System_0".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            selection(drivers, Default::default()),
        )
        .expect("BMC endpoint");
        let bmc = ConnectedBmc::new(
            endpoint,
            mock.bmc,
            mock.service_root.as_ref().clone().restrict_expand().into(),
            None,
            metrics.instrumentation().clone(),
        );
        let bios = bmc.bios().expect("GBx00 BIOS");
        let order = bmc.boot_order().expect("GBx00 boot order");
        let profile = BiosSettings::default();
        let mac = MacAddress::new([2, 0xff, 0xff, 0xff, 0xff, 0xfe]);
        let nic = BootInterfaceSelector::Mac(mac);
        let count = |operation: &str, outcome: &str| {
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", operation),
                    ("outcome", outcome),
                ],
            )
        };

        // Exclude the service-root read that opened the connection.
        drop(mock.http_client.take_requests());
        let v6 = IpAddressFamily::Ipv6;
        assert!(!bios.supports_ipv6_http_boot());
        for (operation, result) in [
            (
                "bios.apply",
                bios.apply_for_family(&profile, Some(&nic), v6)
                    .await
                    .map(drop),
            ),
            (
                "bios.status",
                bios.status_for_family(&profile, Some(&nic), v6)
                    .await
                    .map(drop),
            ),
            (
                "boot_order.configure",
                order.configure_for_family(&nic, v6).await.map(drop),
            ),
            (
                "boot_order.status",
                order.status_for_family(&nic, v6).await.map(drop),
            ),
        ] {
            assert_eq!(result, Err(PlatformError::Unsupported), "{operation}");
            assert_eq!(count(operation, "unsupported"), 1, "{operation}");
        }
        assert!(mock.http_client.take_requests().is_empty());

        // With an empty site profile, only the selected GBx00 driver requires
        // the UEFI shell disabled. Check the drift before the mock takes the write.
        let v4 = IpAddressFamily::Ipv4;
        let status = bios
            .status_for_family(&profile, Some(&nic), v4)
            .await
            .expect("BIOS status");
        assert_eq!(count("bios.status", "ok"), 1);
        assert!(
            status
                .differences
                .iter()
                .any(|diff| diff.key == "EmbeddedUefiShell"
                    && diff.expected == "Disabled"
                    && diff.actual.as_ref().and_then(Value::as_str) == Some("Enabled")),
            "{status:?}"
        );
        assert_eq!(
            bios.apply_for_family(&profile, Some(&nic), v4).await,
            Ok(DriverOutcome::complete())
        );
        assert_eq!(count("bios.apply", "ok"), 1);
        assert!(
            !order
                .status_for_family(&nic, v4)
                .await
                .expect("boot order")
                .boot_interface_first
        );
        assert_eq!(count("boot_order.status", "ok"), 1);
        // The original method and its family-aware alias use the same series.
        order.status(&nic).await.expect("boot order");
        assert_eq!(count("boot_order.status", "ok"), 2);
        assert_eq!(
            order.configure_for_family(&nic, v4).await,
            Ok(DriverOutcome::complete())
        );
        assert_eq!(count("boot_order.configure", "ok"), 1);
        let writes: Vec<_> = mock
            .http_client
            .take_requests()
            .into_iter()
            .filter(|request| request.method == Method::PATCH)
            .map(|request| {
                (
                    request.uri,
                    serde_json::from_slice::<Value>(&request.body).expect("PATCH body"),
                )
            })
            .collect();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert!(writes[0].0.ends_with(BIOS));
        assert_eq!(writes[0].1["Attributes"]["EmbeddedUefiShell"], "Disabled");
        assert!(writes[1].0.ends_with("/Systems/System_0/Settings"));
        assert_eq!(
            writes[1].1["Boot"]["BootOrder"],
            json!(["Boot0000", "Boot0020"])
        );
    }
}
