/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bmc_platform::{DriverOutcome, OpCx, PlatformError, Power, Quirk};
use nv_redfish::core::{ActionError, Bmc};
use nv_redfish::oem::lenovo::SystemResetType;
use nv_redfish::resource::{PowerState, ResetType};

use crate::power::standard::StandardPower;
use crate::power::support::{RestartLog, current_power_state, restart_logged_since};

/// The audit log message XCC writes when the server restarts.
const RESTART_MESSAGES: &[&str] = &["The server is restarted by chassis control command."];

/// Lenovo XClarity Controller power behavior.
///
/// With [`Quirk::LenovoForceRestartHangs`], a ForceRestart powers the host off
/// and, after a wait, back on instead.
pub(crate) struct XccPower;

/// How long the host stays off before it is powered back on in place of a
/// hanging ForceRestart; the host must report off by then.
const FORCE_RESTART_OFF_TIME: Duration = Duration::from_secs(10);

fn needs_off_then_on<B: Bmc>(cx: &OpCx<'_, B>, reset_type: ResetType) -> bool {
    reset_type == ResetType::ForceRestart && cx.has_quirk(Quirk::LenovoForceRestartHangs)
}

async fn off_then_on<B: Bmc>(cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError>
where
    B::Error: ActionError,
{
    if current_power_state(cx).await? != Some(PowerState::Off) {
        StandardPower.set(cx, ResetType::ForceOff).await?;
    }
    tokio::time::sleep(FORCE_RESTART_OFF_TIME).await;
    let state = current_power_state(cx).await?;
    if state != Some(PowerState::Off) {
        return Err(PlatformError::Timeout {
            message: format!(
                "host reports power state {state:?} {}s after ForceOff",
                FORCE_RESTART_OFF_TIME.as_secs()
            ),
        });
    }
    StandardPower.set(cx, ResetType::On).await
}

#[async_trait]
impl<B: Bmc> Power<B> for XccPower
where
    B::Error: ActionError,
{
    fn standard(&self) -> &dyn Power<B> {
        &StandardPower
    }

    async fn ac_power_cycle_supported(&self, _cx: &OpCx<'_, B>) -> Result<bool, PlatformError> {
        Ok(true)
    }

    fn may_use_ipmi_restart(&self, cx: &OpCx<'_, B>, reset_type: ResetType) -> bool {
        !needs_off_then_on(cx, reset_type) && self.standard().may_use_ipmi_restart(cx, reset_type)
    }

    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        reset_type: ResetType,
    ) -> Result<DriverOutcome, PlatformError> {
        match reset_type {
            action if needs_off_then_on(cx, action) => off_then_on(cx).await,
            ResetType::FullPowerCycle => cx
                .system()
                .await?
                .oem_lenovo_actions()
                .map_err(|error| cx.map_redfish_error(error))?
                .ok_or(PlatformError::Unsupported)?
                .system_reset(SystemResetType::AcPowerCycle)
                .await
                .map(DriverOutcome::from)
                .map_err(|error| cx.map_redfish_error(error)),
            other => self.standard().set(cx, other).await,
        }
    }

    async fn restarted_since(
        &self,
        cx: &OpCx<'_, B>,
        since: SystemTime,
    ) -> Result<Option<SystemTime>, PlatformError> {
        restart_logged_since(cx, RestartLog::System("AuditLog"), RESTART_MESSAGES, since).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;
    use tokio::time::Instant;

    use super::*;
    use crate::test_support::{Fixture, body};

    /// The host is powered back on only after it has stayed off for the off
    /// time; a host still on by then fails after that one wait, never on.
    #[tokio::test(start_paused = true)]
    async fn hanging_force_restart_powers_on_only_after_the_host_has_stayed_off() {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        for (power_state, powered_on, writes) in [
            ("Off", true, vec![json!({"ResetType": "On"})]),
            ("On", false, vec![json!({"ResetType": "ForceOff"})]),
        ] {
            let bmc = Fixture::new("Lenovo", "XCC", "1", "1")
                .document(
                    SYSTEM,
                    json!({
                        "@odata.id": SYSTEM,
                        "Id": "1",
                        "Name": "System",
                        "PowerState": power_state,
                        "Actions": {"#ComputerSystem.Reset": {
                            "target": "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset"
                        }},
                    }),
                )
                .build()
                .await;
            let quirks = BTreeSet::from([
                Quirk::LenovoForceRestartHangs,
                Quirk::RedfishRestartCutsDpuPower,
            ]);
            let cx = bmc.cx().await.with_quirks(&quirks);
            let started = Instant::now();

            assert!(!XccPower.may_use_ipmi_restart(&cx, ResetType::ForceRestart));
            let result = XccPower.set(&cx, ResetType::ForceRestart).await;
            if powered_on {
                assert_eq!(result, Ok(DriverOutcome::complete()), "{power_state}");
            } else {
                assert!(
                    matches!(result, Err(PlatformError::Timeout { .. })),
                    "{power_state}: {result:?}"
                );
            }
            assert_eq!(started.elapsed(), FORCE_RESTART_OFF_TIME, "{power_state}");
            assert_eq!(
                bmc.writes().iter().map(body).collect::<Vec<_>>(),
                writes,
                "{power_state}"
            );
        }
    }
}
