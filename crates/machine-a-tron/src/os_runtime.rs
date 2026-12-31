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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::prelude::*;
use bmc_mock::MachineInfo;
use carbide_host_support::lldp_collector::{LldpCollectorResult, LldpNeighbor};
use carbide_host_support::registration::{
    DiscoveryRequest, RegistrationError, register_with_client,
};
use carbide_host_support::run_control::RunControl;
use carbide_instrument::Instrumentation;
use carbide_uuid::machine::{MachineId, MachineInterfaceId};
use carbide_uuid::machine_validation::MachineValidationId;
use rpc::forge::MachineCleanupInfo;
use rpc::forge_agent_control_response::MachineValidation;
use rpc::protos::carbide_api_client::CarbideApiClient;
use scout::{
    CarbideClientError, CarbideClientResult, CloudInitOutcome, DiscoveryKind, ScoutPlatform,
    ScoutRuntime, ScoutTimings,
};
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::BootTpm;
use crate::api_client::{ApiClient, ClientApiError};
use crate::config::{MachineATronContext, MachineConfig};
use crate::lifecycle_timings::OsTimingOverrides;
use crate::machine_state_machine::LiveState;
use crate::tpm::TpmIdentity;

pub(super) type BootExit = Result<eyre::Result<()>, JoinError>;

/// The actor's handle to the currently booted OS. This set is scoped to a
/// single boot, so an exit can never be delivered to its replacement.
pub(super) struct BootRuntime {
    control: RunControl,
    tasks: JoinSet<eyre::Result<()>>,
    paused: Option<OwnedRwLockWriteGuard<()>>,
}

impl BootRuntime {
    pub(super) fn start(
        machine: &MachineInfo,
        interface_id: MachineInterfaceId,
        live_state: Arc<RwLock<LiveState>>,
        config: &MachineConfig,
        context: &MachineATronContext,
    ) -> eyre::Result<Self> {
        let mut inventory = crate::discovery_info::for_machine(machine);
        let is_host = matches!(machine, MachineInfo::Host(_));
        if is_host {
            let state = live_state.read().unwrap();
            let ek = state
                .tpm_identity
                .certificate()
                .ok_or_else(|| eyre::eyre!("simulated host is missing its TPM EK certificate"))?;
            inventory.tpm_ek_certificate = Some(BASE64_STANDARD.encode(ek));
        }

        let (scout_timings, cleanup_duration) = resolve_timings(config, context, is_host);
        let control = RunControl::default();
        let scout = ScoutRuntime::new(
            context.carbide_api_client.clone(),
            context.carbide_client_config.clone(),
            interface_id,
            SimScout {
                inventory,
                measurement: context
                    .app_config
                    .tpm
                    .as_ref()
                    .map(|config| config.measurement.clone()),
                api: context.api_client(),
                is_host,
                reboot_reported: AtomicBool::new(!is_host),
                live_state,
                cleanup_duration,
                cancellation: control.cancellation().clone(),
            },
        );
        let mut tasks = JoinSet::new();
        tasks.spawn(scout.run(control.clone(), scout_timings).in_current_span());
        Ok(Self {
            tasks,
            control,
            paused: None,
        })
    }

    pub(super) async fn exited(&mut self) -> BootExit {
        match self.tasks.join_next().await {
            Some(result) => result,
            None => std::future::pending().await,
        }
    }

    pub(super) async fn set_paused(&mut self, paused: bool) {
        if paused && self.paused.is_none() {
            self.paused = self.control.pause().await;
        } else if !paused {
            self.paused = None;
        }
    }

    pub(super) async fn stop(&mut self) {
        self.control.cancellation().cancel();
        self.paused = None;
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "Joining OS task");
            }
        }
    }
}

fn resolve_timings(
    config: &MachineConfig,
    context: &MachineATronContext,
    is_host: bool,
) -> (ScoutTimings, Duration) {
    let defaults = OsTimingOverrides::default();
    let overrides = config
        .timing_overrides
        .as_ref()
        .map_or(&defaults, |by_role| {
            if is_host {
                &by_role.host.os
            } else {
                &by_role.dpu.os
            }
        });
    let scale = |time: Duration| time.mul_f64(config.acceleration_factor.max(0.0));
    // A zero acceleration factor can remove a fake hardware delay. Recurring
    // RPCs still need a delay to keep a fleet from spinning against Core.
    let interval =
        |value: Option<Duration>, base| scale(value.unwrap_or(base)).max(Duration::from_millis(10));

    let retry = interval(overrides.discovery_retry, config.discovery_retry_interval);
    let scout_poll = interval(overrides.scout_poll, config.scout_run_interval);
    (
        ScoutTimings {
            poll_interval: scout_poll,
            stream_reconnect_interval: interval(
                overrides.scout_stream_reconnect,
                context.app_config.scout_stream_reconnect_interval,
            ),
            startup_retry_interval: Some(retry),
            action_retry_interval: interval(
                overrides.scout_action_retry,
                config.scout_run_interval,
            ),
        },
        scale(overrides.scout_cleanup.unwrap_or(Duration::from_secs(2))),
    )
}

struct SimScout {
    inventory: rpc::DiscoveryInfo,
    measurement: Option<String>,
    api: ApiClient,
    is_host: bool,
    reboot_reported: AtomicBool,
    live_state: Arc<RwLock<LiveState>>,
    cleanup_duration: Duration,
    cancellation: CancellationToken,
}

#[async_trait]
impl ScoutPlatform for SimScout {
    async fn register_embedded(
        &self,
        client: &CarbideApiClient,
        request: DiscoveryRequest,
    ) -> CarbideClientResult<MachineId> {
        let Some(measurement) = self.measurement.clone() else {
            return Ok(register_with_client(client, request).await?.machine_id);
        };
        let ek = match &self.live_state.read().unwrap().tpm_identity {
            TpmIdentity::Active(ek) => Arc::clone(ek),
            TpmIdentity::Stored { .. } => {
                return Err(CarbideClientError::TpmError(
                    "host TPM identity was not initialized".into(),
                ));
            }
        };
        let boot = tokio::task::spawn_blocking(move || BootTpm::new(ek, &measurement))
            .await
            .map_err(|error| CarbideClientError::TpmError(error.to_string()))?
            .map_err(|error| CarbideClientError::TpmError(error.to_string()))?;
        let response =
            self.api
                .discover_with_tpm(request, boot)
                .await
                .map_err(|error| match error {
                    ClientApiError::InvocationError(status) => CarbideClientError::from(status),
                    error => CarbideClientError::TpmError(error.to_string()),
                })?;
        response
            .machine_id
            .ok_or(RegistrationError::MissingMachineId.into())
    }

    fn reports_lldp(&self) -> bool {
        false
    }

    fn registered(&self, machine_id: MachineId) {
        self.live_state.write().unwrap().observed_machine_id = Some(machine_id);
    }

    fn inventory(&self) -> CarbideClientResult<rpc::DiscoveryInfo> {
        Ok(self.inventory.clone())
    }

    fn is_host(&self) -> bool {
        self.is_host
    }

    fn has_tpm(&self, _path: &str) -> bool {
        self.measurement.is_some()
    }

    fn reboot_reported(&self) -> bool {
        self.reboot_reported.load(Ordering::Relaxed)
    }

    fn mark_reboot_reported(&self) -> std::io::Result<()> {
        self.reboot_reported.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn log_tail(&self, _max_bytes: usize) -> String {
        String::new()
    }

    async fn cloud_init_outcome(&self) -> CloudInitOutcome {
        CloudInitOutcome::Clean
    }

    async fn lldp_neighbors(&self) -> LldpCollectorResult<Vec<LldpNeighbor>> {
        Ok(Vec::new())
    }

    async fn prepare_discovery(
        &self,
        _tpm_path: &str,
        _kind: DiscoveryKind,
    ) -> CarbideClientResult<()> {
        Ok(())
    }

    async fn cleanup(
        &self,
        machine_id: &MachineId,
        _instrumentation: &Instrumentation,
    ) -> CarbideClientResult<MachineCleanupInfo> {
        use rpc::forge::machine_cleanup_info::{CleanupResult, CleanupStepResult};

        // Keep the cleanup state observable while the simulated disk is scrubbed.
        if self
            .cancellation
            .run_until_cancelled(tokio::time::sleep(self.cleanup_duration))
            .await
            .is_none()
        {
            return Err(CarbideClientError::GenericError(
                "simulated cleanup interrupted".to_string(),
            ));
        }
        let ok = Some(CleanupStepResult {
            result: CleanupResult::Ok as i32,
            message: String::new(),
        });
        Ok(MachineCleanupInfo {
            machine_id: Some(*machine_id),
            nvme: ok.clone(),
            ram: ok.clone(),
            mem_overwrite: ok.clone(),
            ib: ok,
            ..Default::default()
        })
    }

    async fn validate(
        &self,
        _config: &scout::Options,
        _machine_id: &MachineId,
        _validation_id: MachineValidationId,
        _task: MachineValidation,
        _instrumentation: &Instrumentation,
    ) -> CarbideClientResult<()> {
        Ok(())
    }

    fn mlx_unavailable(&self) -> Option<&'static str> {
        Some("machine-a-tron does not simulate Mellanox ScoutStream requests")
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test]
    async fn pause_waits_for_in_flight_work_and_stop_joins_a_paused_boot() {
        let control = RunControl::default();
        let (started, wait_for_start) = oneshot::channel();
        let (release, wait_for_release) = oneshot::channel();
        let (stopped, wait_for_stop) = oneshot::channel();
        let mut tasks = JoinSet::new();
        let worker = control.child();
        tasks.spawn(async move {
            let active = worker.enter().await.unwrap();
            started.send(()).unwrap();
            wait_for_release.await.unwrap();
            drop(active);
            // A paused service must still be able to shut down.
            assert!(worker.enter().await.is_none());
            stopped.send(()).unwrap();
            Ok(())
        });
        let mut boot = BootRuntime {
            control,
            tasks,
            paused: None,
        };
        wait_for_start.await.unwrap();
        {
            let pause = boot.set_paused(true);
            tokio::pin!(pause);
            tokio::select! {
                biased;
                () = &mut pause => panic!("pause acknowledged while an operation was in flight"),
                () = std::future::ready(()) => {}
            }
            release.send(()).unwrap();
            pause.await;
        }
        tokio::time::timeout(Duration::from_secs(1), boot.stop())
            .await
            .unwrap();
        wait_for_stop.await.unwrap();
        assert!(boot.tasks.is_empty());
    }
}
