/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    DriverOutcome, Lockdown, LockdownDesiredState, LockdownScope, LockdownStatus, OpCx,
    PlatformError, Quirk,
};
use nv_redfish::core::Bmc;
use nv_redfish::oem::supermicro::kcs_interface::Privilege;

use crate::lockdown::supermicro::support::{
    find_controls, host_interface_enabled, kcs_privilege, kcs_signal, set_host_interfaces,
    set_kcs_privilege, set_sys_lockdown, sys_lockdown, sys_lockdown_scope,
};
use crate::lockdown::support::{reported, signal, state_from_signals, status};

/// Supermicro lockdown driver.
///
/// Host lockdown disables the host interfaces and then drops KCS to callback
/// privilege, and unlocking reverses that order; BMC lockdown is the OEM
/// `SysLockdown` switch, which must be cleared before any other write and set
/// after them, so a lock clears a switch that is already on. An unlock leaves
/// a switch that is already off alone, since a BMC without the license for
/// that write refuses it. With
/// [`Quirk::SupermicroHostInterfaceRequired`] the host interfaces stay up
/// while locked and are only re-enabled on unlock. Every control a change
/// writes is found before the first write, so a BMC missing one is left as
/// it was rather than half locked.
pub(crate) struct SmcLockdown;

#[async_trait]
impl<B: Bmc> Lockdown<B> for SmcLockdown {
    async fn status(&self, cx: &OpCx<'_, B>) -> Result<LockdownStatus, PlatformError> {
        let lockdown = sys_lockdown(cx).await?;
        let privilege = kcs_privilege(cx).await?;
        let host_interface = host_interface_enabled(cx).await?;

        let host_interface_signal = if cx.has_quirk(Quirk::SupermicroHostInterfaceRequired) {
            // The interface stays up while locked, so it only gates unlocking.
            (true, host_interface == Some(true))
        } else {
            signal(host_interface, false, true)
        };
        let host = state_from_signals(&[kcs_signal(privilege), host_interface_signal]);
        let bmc = state_from_signals(&[signal(lockdown, true, false)]);
        Ok(status(
            host,
            bmc,
            format!(
                "sys_lockdown={}, kcs={}, host_interface={}",
                reported(&lockdown),
                reported(&privilege),
                reported(&host_interface)
            ),
        ))
    }

    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        scope: LockdownScope,
        desired: LockdownDesiredState,
    ) -> Result<DriverOutcome, PlatformError> {
        let sys_lockdown = sys_lockdown_scope(scope)?;
        let enabled = desired == LockdownDesiredState::Enabled;
        let switch = find_controls(cx, scope, enabled).await?;
        let switch_on = switch == Some(true);
        let host = matches!(scope, LockdownScope::Host | LockdownScope::All);
        let mut outcome = DriverOutcome::complete();
        // The switch blocks the host writes, so a lock clears it first only
        // when host writes follow. An unlock clears it unless it reads off.
        let clear_switch = if enabled {
            host && switch_on
        } else {
            switch != Some(false)
        };
        if sys_lockdown && clear_switch {
            outcome = outcome.merge(set_sys_lockdown(cx, false).await?);
        }
        if host {
            if enabled {
                if !cx.has_quirk(Quirk::SupermicroHostInterfaceRequired) {
                    outcome = outcome.merge(set_host_interfaces(cx, false).await?);
                }
                outcome = outcome.merge(set_kcs_privilege(cx, Privilege::Callback).await?);
            } else {
                outcome = outcome.merge(set_kcs_privilege(cx, Privilege::Administrator).await?);
                outcome = outcome.merge(set_host_interfaces(cx, true).await?);
            }
        }
        if enabled && sys_lockdown && (host || !switch_on) {
            outcome = outcome.merge(set_sys_lockdown(cx, true).await?);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::*;
    use crate::test_support::{Fixture, body, path};

    const MANAGER: &str = "/redfish/v1/Managers/1";
    const HOST_INTERFACES: &str = "/redfish/v1/Managers/1/HostInterfaces";
    const HOST_INTERFACE: &str = "/redfish/v1/Managers/1/HostInterfaces/1";
    const SYSTEM: &str = "/redfish/v1/Systems/1";
    const KCS: &str = "/redfish/v1/Managers/1/Oem/Supermicro/KCSInterface";
    const SYS_LOCKDOWN: &str = "/redfish/v1/Managers/1/Oem/Supermicro/SysLockdown";

    /// A full lockdown clears a switch that is already on before the writes it
    /// blocks, and writes nothing when the BMC lacks the KCS control. A BMC
    /// lockdown leaves a switch that is already on alone.
    #[tokio::test]
    async fn lockdown_clears_the_switch_only_before_the_writes_it_blocks() {
        let interface = (HOST_INTERFACE, json!({"InterfaceEnabled": false}));
        let kcs = (KCS, json!({"Privilege": "Callback"}));
        let switch = |enabled| (SYS_LOCKDOWN, json!({"SysLockdownEnabled": enabled}));
        for (scenario, scope, switch_on, has_kcs, expected) in [
            (
                "full lockdown, switch off",
                LockdownScope::All,
                false,
                true,
                Ok(vec![interface.clone(), kcs.clone(), switch(true)]),
            ),
            (
                "full lockdown, switch already on",
                LockdownScope::All,
                true,
                true,
                Ok(vec![
                    switch(false),
                    interface.clone(),
                    kcs.clone(),
                    switch(true),
                ]),
            ),
            (
                "full lockdown, no KCS control",
                LockdownScope::All,
                true,
                false,
                Err(()),
            ),
            (
                "BMC lockdown, switch off",
                LockdownScope::Bmc,
                false,
                true,
                Ok(vec![switch(true)]),
            ),
            (
                "BMC lockdown, switch already on",
                LockdownScope::Bmc,
                true,
                true,
                Ok(vec![]),
            ),
        ] {
            let mut supermicro = json!({"SysLockdown": {"@odata.id": SYS_LOCKDOWN}});
            if has_kcs {
                supermicro["KCSInterface"] = json!({"@odata.id": KCS});
            }
            let bmc = Fixture::new("Supermicro", "", "1", "1")
                .document(
                    MANAGER,
                    json!({
                        "@odata.id": MANAGER,
                        "Id": "1",
                        "Name": "Manager",
                        "HostInterfaces": {"@odata.id": HOST_INTERFACES},
                        "Oem": {"Supermicro": supermicro},
                    }),
                )
                .document(
                    HOST_INTERFACES,
                    json!({
                        "@odata.id": HOST_INTERFACES,
                        "@odata.type": "#HostInterfaceCollection.HostInterfaceCollection",
                        "Name": "Host Interface Collection",
                        "Members": [{"@odata.id": HOST_INTERFACE}],
                    }),
                )
                .document(
                    HOST_INTERFACE,
                    json!({
                        "@odata.id": HOST_INTERFACE,
                        "Id": "1",
                        "Name": "Host Interface",
                        "InterfaceEnabled": true,
                    }),
                )
                .document(
                    KCS,
                    json!({"@odata.id": KCS, "Id": "KCSInterface", "Name": "KCS Interface",
                           "Privilege": "Administrator"}),
                )
                .document(
                    SYS_LOCKDOWN,
                    json!({"@odata.id": SYS_LOCKDOWN, "Id": "SysLockdown",
                           "Name": "System Lockdown", "SysLockdownEnabled": switch_on}),
                )
                .build()
                .await;
            let cx = bmc.cx().await;

            let result = SmcLockdown
                .set(&cx, scope, LockdownDesiredState::Enabled)
                .await;
            let recorded = bmc.writes();
            let writes: Vec<(&str, serde_json::Value)> = recorded
                .iter()
                .map(|write| (path(write), body(write)))
                .collect();
            match expected {
                Ok(expected) => {
                    result.unwrap_or_else(|error| panic!("{scenario}: {error}"));
                    assert_eq!(writes, expected, "{scenario}");
                }
                Err(()) => {
                    assert!(
                        matches!(result, Err(PlatformError::Unsupported)),
                        "{scenario}: {result:?}"
                    );
                    assert!(writes.is_empty(), "{scenario}: {writes:?}");
                }
            }
        }
    }

    /// An unlock writes the switch only when it is on or unreported, so a BMC
    /// that refuses the write can still be unlocked once the switch is off.
    #[tokio::test]
    async fn unlock_skips_a_switch_that_is_already_off() {
        let kcs = (KCS, json!({"Privilege": "Administrator"}));
        let interface = (HOST_INTERFACE, json!({"InterfaceEnabled": true}));
        let clear = (SYS_LOCKDOWN, json!({"SysLockdownEnabled": false}));
        for (scenario, scope, switch, expected) in [
            (
                "full unlock, switch off",
                LockdownScope::All,
                Some(false),
                vec![kcs.clone(), interface.clone()],
            ),
            (
                "full unlock, switch on",
                LockdownScope::All,
                Some(true),
                vec![clear.clone(), kcs.clone(), interface.clone()],
            ),
            (
                "full unlock, switch unreported",
                LockdownScope::All,
                None,
                vec![clear.clone(), kcs, interface],
            ),
            (
                "BMC unlock, switch off",
                LockdownScope::Bmc,
                Some(false),
                vec![],
            ),
            (
                "BMC unlock, switch on",
                LockdownScope::Bmc,
                Some(true),
                vec![clear.clone()],
            ),
            (
                "BMC unlock, switch unreported",
                LockdownScope::Bmc,
                None,
                vec![clear],
            ),
        ] {
            let mut sys_lockdown = json!({
                "@odata.id": SYS_LOCKDOWN,
                "Id": "SysLockdown",
                "Name": "System Lockdown",
            });
            if let Some(enabled) = switch {
                sys_lockdown["SysLockdownEnabled"] = json!(enabled);
            }
            let bmc = Fixture::new("Supermicro", "", "1", "1")
                .document(
                    MANAGER,
                    json!({
                        "@odata.id": MANAGER,
                        "Id": "1",
                        "Name": "Manager",
                        "HostInterfaces": {"@odata.id": HOST_INTERFACES},
                        "Oem": {"Supermicro": {
                            "KCSInterface": {"@odata.id": KCS},
                            "SysLockdown": {"@odata.id": SYS_LOCKDOWN},
                        }},
                    }),
                )
                .document(
                    HOST_INTERFACES,
                    json!({
                        "@odata.id": HOST_INTERFACES,
                        "@odata.type": "#HostInterfaceCollection.HostInterfaceCollection",
                        "Name": "Host Interface Collection",
                        "Members": [{"@odata.id": HOST_INTERFACE}],
                    }),
                )
                .document(
                    HOST_INTERFACE,
                    json!({
                        "@odata.id": HOST_INTERFACE,
                        "Id": "1",
                        "Name": "Host Interface",
                        "InterfaceEnabled": false,
                    }),
                )
                .document(
                    KCS,
                    json!({"@odata.id": KCS, "Id": "KCSInterface", "Name": "KCS Interface",
                           "Privilege": "Callback"}),
                )
                .document(SYS_LOCKDOWN, sys_lockdown)
                .build()
                .await;
            let cx = bmc.cx().await;

            SmcLockdown
                .set(&cx, scope, LockdownDesiredState::Disabled)
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));

            let recorded = bmc.writes();
            let writes: Vec<(&str, serde_json::Value)> = recorded
                .iter()
                .map(|write| (path(write), body(write)))
                .collect();
            assert_eq!(writes, expected, "{scenario}");
        }
    }

    #[tokio::test]
    async fn host_lockdown_leaves_a_required_host_interface_up() {
        let mgx_c2 = [Quirk::SupermicroMgxC2, Quirk::SupermicroIpmiHostInterface];
        for (scenario, required, expected) in [
            (
                "host interface optional",
                false,
                vec![HOST_INTERFACE, SYSTEM],
            ),
            ("host interface required", true, vec![SYSTEM]),
        ] {
            let bmc = Fixture::new("Supermicro", "", "1", "1")
                .document(
                    MANAGER,
                    json!({
                        "@odata.id": MANAGER,
                        "Id": "1",
                        "Name": "Manager",
                        "HostInterfaces": {"@odata.id": HOST_INTERFACES},
                    }),
                )
                .document(
                    HOST_INTERFACES,
                    json!({
                        "@odata.id": HOST_INTERFACES,
                        "@odata.type": "#HostInterfaceCollection.HostInterfaceCollection",
                        "Name": "Host Interface Collection",
                        "Members": [{"@odata.id": HOST_INTERFACE}],
                    }),
                )
                .document(
                    HOST_INTERFACE,
                    json!({
                        "@odata.id": HOST_INTERFACE,
                        "Id": "1",
                        "Name": "Host Interface",
                        "InterfaceEnabled": true,
                    }),
                )
                .build()
                .await;
            let mut quirks = BTreeSet::from(mgx_c2);
            if required {
                quirks.insert(Quirk::SupermicroHostInterfaceRequired);
            }
            let cx = bmc.cx().await.with_quirks(&quirks);

            SmcLockdown
                .set(&cx, LockdownScope::Host, LockdownDesiredState::Enabled)
                .await
                .expect("host lockdown succeeds");

            assert_eq!(
                bmc.writes().iter().map(path).collect::<Vec<_>>(),
                expected,
                "{scenario}"
            );
        }
    }
}
