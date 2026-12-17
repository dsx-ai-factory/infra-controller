/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::time::SystemTime;

use async_trait::async_trait;
use bmc_platform::{DriverOutcome, OpCx, PlatformError, Power};
use nv_redfish::core::{ActionError, Bmc};
use nv_redfish::resource::ResetType;

use crate::power::standard::StandardPower;
use crate::power::support::{RedfishPowerExt as _, RestartLog, restart_logged_since};

/// The Integrated Event Log messages iLO writes when the server restarts or
/// powers back on.
const RESTART_MESSAGES: &[&str] = &["Server reset.", "Server power restored."];

/// HPE iLO power behavior.
///
/// iLO maps `ForceRestart` to a graceful restart, and its auxiliary power
/// cycle is only accepted while the host is off, so a request on a host that
/// is not yet off forces it off and answers `NotReady` until it is.
pub(crate) struct IloPower;

/// Posts the iLO auxiliary power cycle, which the BMC accepts only while the host is off.
async fn aux_power_cycle<B: Bmc>(cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError>
where
    B::Error: ActionError,
{
    cx.system()
        .await?
        .oem_hpe_actions()
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?
        .aux_power_cycle()
        .await
        .map(DriverOutcome::from)
        .map_err(|error| cx.map_redfish_error(error))
}

#[async_trait]
impl<B: Bmc> Power<B> for IloPower
where
    B::Error: ActionError,
{
    fn standard(&self) -> &dyn Power<B> {
        &StandardPower
    }

    async fn ac_power_cycle_supported(&self, _cx: &OpCx<'_, B>) -> Result<bool, PlatformError> {
        Ok(true)
    }

    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        reset_type: ResetType,
    ) -> Result<DriverOutcome, PlatformError> {
        match reset_type {
            ResetType::ForceRestart => self.standard().set(cx, ResetType::GracefulRestart).await,
            ResetType::FullPowerCycle => {
                cx.ensure_host_off().await?;
                aux_power_cycle(cx).await
            }
            other => self.standard().set(cx, other).await,
        }
    }

    async fn restarted_since(
        &self,
        cx: &OpCx<'_, B>,
        since: SystemTime,
    ) -> Result<Option<SystemTime>, PlatformError> {
        restart_logged_since(cx, RestartLog::Manager("IEL"), RESTART_MESSAGES, since).await
    }
}

#[cfg(test)]
mod tests {
    use bmc_platform::{PlatformIdentity, SystemIdentity};
    use nv_redfish::resource::PowerState;

    use super::*;

    const AUX_CYCLE: &str =
        "/redfish/v1/Systems/1/Actions/Oem/Hpe/HpeComputerSystemExt.SystemReset";

    /// Against the simulated HPE host: a full power cycle on a running host forces
    /// it off and answers `NotReady`; once the host is off, it posts iLO's auxiliary
    /// power cycle to the action the system advertises, and the host stays off for
    /// the controller to power on.
    #[tokio::test]
    async fn full_power_cycle_forces_the_host_off_then_posts_the_aux_cycle() {
        let bmc = bmc_mock::test_support::hpe_proliant_dl380a_gen11_bmc().await;
        let identity = PlatformIdentity {
            system: Some(SystemIdentity {
                id: "1".to_string(),
                ..SystemIdentity::default()
            }),
            ..PlatformIdentity::default()
        };
        assert!(bmc.state.system_state.set_power_state(PowerState::On));

        let cx = OpCx::new(bmc.bmc.as_ref(), bmc.service_root.as_ref(), &identity);
        let outcome = IloPower.set(&cx, ResetType::FullPowerCycle).await;
        assert!(
            matches!(outcome, Err(PlatformError::NotReady { .. })),
            "{outcome:?}"
        );
        let requests = bmc.http_client.take_requests();
        assert!(
            !requests
                .iter()
                .any(|request| request.uri.ends_with(AUX_CYCLE)),
            "the aux cycle must wait for the host to be off"
        );

        let cx = OpCx::new(bmc.bmc.as_ref(), bmc.service_root.as_ref(), &identity);
        let outcome = IloPower
            .set(&cx, ResetType::FullPowerCycle)
            .await
            .expect("the aux cycle is accepted once the host is off");
        assert_eq!(outcome, DriverOutcome::complete());
        let requests = bmc.http_client.take_requests();
        let request = requests
            .iter()
            .find(|request| request.method == "POST" && request.uri.ends_with(AUX_CYCLE))
            .expect("the aux cycle was posted to the advertised action");
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("a JSON body");
        assert_eq!(body["ResetType"], "AuxCycle");
        let cx = OpCx::new(bmc.bmc.as_ref(), bmc.service_root.as_ref(), &identity);
        assert_eq!(
            crate::power::support::current_power_state(&cx)
                .await
                .expect("the power state reads"),
            Some(PowerState::Off),
            "an AC power cycle leaves the host off"
        );
    }
}
