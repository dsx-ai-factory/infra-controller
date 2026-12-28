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
use std::future::Future;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use carbide_host_support::registration::{DiscoveryRequest, register_with_client};
use carbide_host_support::run_control::RunControl;
use carbide_instrument::Instrumentation;
use carbide_network::virtualization::VpcVirtualizationType;
use carbide_uuid::machine::{DpuMachineId, MachineInterfaceId};
use mac_address::MacAddress;
use rpc::forge::{self, DpuNetworkStatus, ManagedHostNetworkConfigResponse};
use rpc::protos::carbide_api_client::CarbideApiClient;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::ethernet_virtualization::{self, Hostname, NvuePlatform, ServiceAddresses};
use crate::main_loop::{
    CurrentNetworkVersion, ack_network_config_update, effective_virtualization_type,
    ipv6_unicast_health_enabled, record_network_status_on_client,
    require_dhcp_before_ipv6_only_network_update, set_astra_config_status,
};
use crate::periodic_config_fetcher::{
    InstanceMetadata, PeriodicConfigFetcher, PeriodicConfigFetcherConfig,
    PeriodicConfigFetcherReader,
};
use crate::util::jittered_interval;
use crate::{HBNDeviceNames, Registration, registration_factory_mac};

/// OS inputs and effects for the DPU agent's network reconciliation.
#[async_trait]
pub trait AgentPlatform: Send {
    fn registered(&self, _machine_id: DpuMachineId) {}

    fn health(&self) -> Option<rpc::health::HealthReport> {
        None
    }

    /// Prepares local HBN access and returns the configured virtualization override.
    async fn prepare_network(&mut self) -> eyre::Result<Option<VpcVirtualizationType>> {
        Ok(None)
    }

    /// Reconciles DHCP and reports whether its local configuration changed.
    async fn apply_dhcp(&mut self, plan: &AgentNetworkPlan<'_>) -> eyre::Result<bool>;

    fn supplemental_config(&self) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    fn nvue_before_fmds(&self) -> bool {
        false
    }

    async fn apply_fmds(&mut self, _conf: &ManagedHostNetworkConfigResponse) -> eyre::Result<()> {
        Ok(())
    }

    /// Applies the NVUE configuration and reports whether it changed.
    async fn apply_nvue(&mut self, plan: &AgentNetworkPlan<'_>) -> eyre::Result<bool>;

    async fn apply_astra_attachments(
        &mut self,
        _config: &forge::AstraConfig,
    ) -> Option<eyre::Result<forge::AstraConfigStatus>> {
        None
    }

    async fn ensure_mtu(&mut self) {}

    /// Returns whether the required OVS restart has completed.
    async fn restart_ovs(
        &mut self,
        _conf: &ManagedHostNetworkConfigResponse,
        _status: &mut DpuNetworkStatus,
    ) -> bool {
        true
    }

    async fn interfaces(
        &mut self,
        plan: &AgentNetworkPlan<'_>,
    ) -> eyre::Result<Vec<forge::InstanceInterfaceStatusObservation>>;

    async fn update_interface_state(&mut self, _plan: &AgentNetworkPlan<'_>, _applied: bool) {}

    async fn stop_network(&mut self) {}
}

/// Inputs to the agent's network planners.
pub struct AgentNetworkPlan<'a> {
    pub desired: &'a ManagedHostNetworkConfigResponse,
    pub machine_id: DpuMachineId,
    pub(super) factory_mac: MacAddress,
    pub(super) virtualization_type: VpcVirtualizationType,
    pub(super) supplemental_config: Option<String>,
}

impl AgentNetworkPlan<'_> {
    /// Simulated DPUs use the host listener from the gRPC DHCP configuration.
    pub fn simulated_host_dhcp_address(&self) -> eyre::Result<Option<Ipv4Addr>> {
        let device_names = HBNDeviceNames::hbn_23();
        Ok(ethernet_virtualization::prepare_dhcp_grpc_update(
            self.desired,
            &ServiceAddresses::fake(),
            device_names.clone(),
            None,
        )?
        .and_then(|update| update.host_address(device_names.reps[0])))
    }

    pub fn render_simulated_nvue(&self, hostname: String) -> eyre::Result<String> {
        ethernet_virtualization::render_nvue(
            self.virtualization_type,
            self.desired,
            &ServiceAddresses::fake(),
            NvuePlatform {
                hostname: || Ok(Hostname::unqualified(hostname)),
                hbn_version: "2.3.0-doca2.9.0".to_string(),
                device_names: HBNDeviceNames::hbn_23(),
                is_dpu_os: true,
            },
            self.supplemental_config.as_deref(),
            None,
        )
    }
    pub async fn observe_interfaces<F>(
        &self,
        virtual_mac: impl Fn(u32) -> F,
    ) -> eyre::Result<Vec<forge::InstanceInterfaceStatusObservation>>
    where
        F: std::future::Future<Output = Option<String>> + Send,
    {
        ethernet_virtualization::build_interface_observations(
            self.desired,
            self.factory_mac,
            virtual_mac,
        )
        .await
    }
}

/// The platform's HBN did not answer while the network was being prepared: HBN is
/// restarting, so the service skips the network for this iteration instead of stopping.
#[derive(Debug)]
pub(super) struct HbnUnreachable;

impl std::fmt::Display for HbnUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HBN did not answer")
    }
}

impl std::error::Error for HbnUnreachable {}

#[derive(Default)]
pub(super) struct NetworkUpdate {
    pub(super) has_changed_configs: bool,
    pub(super) has_changed_hbn_config: bool,
    /// HBN and DHCP have applied the current desired configuration.
    pub(super) applied: bool,
    pub(super) check_ipv6_unicast: bool,
    pub(super) dhcp_server_update: Option<eyre::Result<()>>,
}

pub(super) async fn reconcile_network(
    platform: &mut impl AgentPlatform,
    version: &mut CurrentNetworkVersion,
    conf: &Arc<ManagedHostNetworkConfigResponse>,
    instance_data: Option<&InstanceMetadata>,
    identity: &Registration,
    status: &mut DpuNetworkStatus,
    config_reader: &PeriodicConfigFetcherReader,
) -> eyre::Result<NetworkUpdate> {
    let override_type = platform.prepare_network().await?;
    tracing::trace!(network_config = ?conf, "Desired network config");
    let virtualization_type = effective_virtualization_type(conf, override_type)?;
    let mut update = NetworkUpdate {
        check_ipv6_unicast: ipv6_unicast_health_enabled(conf, virtualization_type),
        ..Default::default()
    };
    let mut plan = AgentNetworkPlan {
        desired: conf,
        machine_id: identity.machine_id,
        factory_mac: identity.factory_mac_address,
        virtualization_type,
        supplemental_config: None,
    };
    let dhcp_result = platform.apply_dhcp(&plan).await;
    // Read supplemental configuration each time so mounted-file edits take effect.
    let supplemental = platform.supplemental_config();
    let mut hbn_attempted = false;
    let mut nvue_applied_before_fmds = false;
    let update_result = async {
        require_dhcp_before_ipv6_only_network_update(conf, &dhcp_result)?;
        plan.supplemental_config = supplemental?;
        if version.matches_versions_from(conf, plan.supplemental_config.as_deref()) {
            tracing::debug!(current_network_version = ?version, "No configuration change, skipping HBN updates");
            return Ok(false);
        }

        let nvue_first = platform.nvue_before_fmds();
        if !nvue_first {
            // Preserve IPv4 address and route setup before NVUE.
            platform.apply_fmds(conf).await?;
        }
        hbn_attempted = true;
        let changed = platform.apply_nvue(&plan).await?;
        if nvue_first {
            // Quarantine must reach NVUE even when an IPv6 metadata address is tentative.
            nvue_applied_before_fmds = true;
            update.has_changed_hbn_config = changed;
            update.has_changed_configs = changed;
            platform.apply_fmds(conf).await?;
        }
        Ok(changed)
    }
    .await;

    // Maintenance-only delivery must not reconcile Weave attachments.
    let mut astra_config_status = None;
    if let Some(astra_config) = conf.astra_config.as_ref()
        && astra_config.is_attachment_config_present.unwrap_or(true)
    {
        astra_config_status = platform.apply_astra_attachments(astra_config).await;
    }

    let latest = config_reader.net_conf_read();
    let version_recorded = version.record_reconciled_version(
        conf,
        latest.as_deref(),
        plan.supplemental_config.as_deref(),
        hbn_attempted,
        &update_result,
        &dhcp_result,
    );
    match (update_result, &dhcp_result) {
        (Ok(hbn_changed), Ok(dhcp_changed)) => {
            update.has_changed_hbn_config = hbn_changed;
            update.has_changed_configs = hbn_changed || *dhcp_changed;
            if version_recorded {
                update.applied = true;
                platform.ensure_mtu().await;
                if platform.restart_ovs(conf, status).await {
                    ack_network_config_update(
                        conf,
                        instance_data,
                        version.service_observation(),
                        status,
                    );
                }
                match platform.interfaces(&plan).await {
                    Ok(interfaces) => status.interfaces = interfaces,
                    Err(err) => status.network_config_error = Some(err.to_string()),
                }
            } else {
                tracing::info!("Desired network configuration changed during the update");
            }
        }
        (update_result, dhcp_result) => {
            let mut errors = Vec::new();
            if nvue_applied_before_fmds {
                // Restart OVS after a completed NVUE transition even if FMDS still needs to retry.
                platform.restart_ovs(conf, status).await;
                if let Some(error) = status.network_config_error.take() {
                    errors.push(error);
                }
            }
            if let Err(err) = update_result {
                errors.push(format!("update={err:#}"));
            }
            if let Err(err) = dhcp_result {
                errors.push(format!("dhcp={err:#}"));
            }
            let err = eyre::eyre!("network update failed: {}", errors.join(", "));
            tracing::error!(error = format!("{err:#}"), "Writing network configuration");
            status.network_config_error = Some(err.to_string());
        }
    }
    update.dhcp_server_update = Some(dhcp_result.map(|_| ()));

    if let Some(result) = astra_config_status {
        set_astra_config_status(conf.astra_config.as_ref(), result, status);
    }

    platform.update_interface_state(&plan, update.applied).await;
    Ok(update)
}

/// Scheduling inputs for the DPU agent's long-running service.
#[derive(Clone, Copy)]
pub struct AgentTimings {
    pub config_fetch_interval: Duration,
    pub active_interval: Duration,
    pub idle_interval: Duration,
    /// The embedded boot can retry while Site Explorer associates a device.
    pub startup_retry_interval: Option<Duration>,
}

#[async_trait]
pub(super) trait AgentServicePlatform: Send {
    type Network: AgentPlatform;

    fn network(&mut self) -> &mut Self::Network;

    async fn begin_status(&mut self, _status: &mut DpuNetworkStatus) {}

    async fn prepare_network_status(
        &mut self,
        _config: &ManagedHostNetworkConfigResponse,
        _status: &mut DpuNetworkStatus,
    ) -> eyre::Result<()> {
        Ok(())
    }

    fn network_ready(&self) -> bool {
        true
    }

    /// Whether the HBN config the platform applied may have been lost since the last call, so
    /// the next update must push it again even if Core's versions did not change.
    fn take_applied_config_lost(&mut self) -> bool {
        false
    }

    async fn observe(
        &mut self,
        config: &Arc<ManagedHostNetworkConfigResponse>,
        instance: Option<Arc<InstanceMetadata>>,
        update: &NetworkUpdate,
        status: &mut DpuNetworkStatus,
    ) -> bool;

    async fn report_status(&mut self, status: DpuNetworkStatus) -> eyre::Result<bool>;

    async fn reset_network(&mut self) {}

    async fn maintain(&mut self, _iteration: &IterationObservation) -> bool {
        false
    }

    fn wake(&mut self) {}
}

pub(super) struct IterationObservation {
    pub(super) started: Instant,
    pub(super) healthy: bool,
    pub(super) has_changed_configs: bool,
    pub(super) missing_config: bool,
    pub(super) status: DpuNetworkStatus,
}

/// Shared configuration, reconciliation and reporting loop. Process setup
/// supplies the network platform, Core transport and wake/shutdown controls.
pub(super) struct AgentService<'a> {
    pub(super) config_reader: &'a PeriodicConfigFetcherReader,
    pub(super) identity: Registration,
    pub(super) build_version: &'a str,
    pub(super) timings: AgentTimings,
    pub(super) exit_when_removed: bool,
}

impl AgentService<'_> {
    pub(super) async fn run(
        &self,
        platform: &mut impl AgentServicePlatform,
        control: &RunControl,
        mut wake: Option<watch::Receiver<()>>,
    ) -> eyre::Result<()> {
        let mut version = CurrentNetworkVersion::default();
        let mut seen_blank = false;
        while let Some(active) = control.enter().await {
            let mut observation = IterationObservation {
                started: Instant::now(),
                healthy: false,
                has_changed_configs: false,
                missing_config: true,
                status: DpuNetworkStatus {
                    dpu_machine_id: Some(self.identity.machine_id),
                    dpu_agent_version: Some(self.build_version.to_string()),
                    // Core sets the observation timestamp on receipt.
                    ..Default::default()
                },
            };
            platform.begin_status(&mut observation.status).await;
            if let Some(conf) = self.config_reader.net_conf_read() {
                let status = &mut observation.status;
                platform.prepare_network_status(&conf, status).await?;
                let instance = self.config_reader.meta_data_conf_reader();
                if platform.take_applied_config_lost() {
                    version = CurrentNetworkVersion::default();
                }
                let update = if platform.network_ready() {
                    match reconcile_network(
                        platform.network(),
                        &mut version,
                        &conf,
                        instance.as_deref(),
                        &self.identity,
                        status,
                        self.config_reader,
                    )
                    .await
                    {
                        Ok(update) => update,
                        Err(err) if err.is::<HbnUnreachable>() => NetworkUpdate::default(),
                        Err(err) => return Err(err),
                    }
                } else {
                    NetworkUpdate::default()
                };
                observation.healthy = platform.observe(&conf, instance, &update, status).await;
                observation.has_changed_configs = update.has_changed_configs;
                observation.missing_config = false;
                seen_blank = false;

                // Keep the small set of report fields needed by Linux's loop metrics.
                let report = std::mem::replace(
                    status,
                    DpuNetworkStatus {
                        network_config_version: status.network_config_version.clone(),
                        instance_network_config_version: status
                            .instance_network_config_version
                            .clone(),
                        instance_config_version: status.instance_config_version.clone(),
                        dpu_extension_service_version: status.dpu_extension_service_version.clone(),
                        instance_id: status.instance_id,
                        dpu_health: status.dpu_health.clone(),
                        network_config_error: status.network_config_error.clone(),
                        ..Default::default()
                    },
                );
                observation.healthy &= platform.report_status(report).await?;
            } else {
                if self.exit_when_removed && self.config_reader.machine_removed() {
                    eyre::bail!("DPU {} was removed", self.identity.machine_id);
                }
                // Reset only after two consecutive empty snapshots, as in the Linux agent.
                if seen_blank {
                    platform.reset_network().await;
                }
                seen_blank = true;
            }

            if platform.maintain(&observation).await {
                break;
            }
            let interval = if observation.missing_config
                || !observation.healthy
                || observation.has_changed_configs
            {
                self.timings.active_interval
            } else {
                self.timings.idle_interval
            };
            let delay = jittered_interval(interval, &mut rand::rng());
            drop(active);
            tokio::select! {
                biased;
                () = control.cancellation().cancelled() => break,
                () = async {
                    if let Some(wake) = &mut wake && wake.changed().await.is_ok() {
                        return;
                    }
                    std::future::pending::<()>().await;
                } => platform.wake(),
                () = tokio::time::sleep(delay) => {}
            }
        }
        Ok(())
    }
}

async fn register_boot<F: Future<Output = eyre::Result<Registration>> + Send>(
    control: &RunControl,
    retry: Option<Duration>,
    mut attempt: impl FnMut() -> F + Send,
) -> eyre::Result<Option<Registration>> {
    while let Some(active) = control.enter().await {
        let result = control.cancellation().run_until_cancelled(attempt()).await;
        drop(active);
        match result {
            Some(Ok(registration)) => return Ok(Some(registration)),
            Some(Err(error)) => {
                let Some(delay) = retry else {
                    return Err(error);
                };
                tracing::debug!(%error, "DPU startup pending");
                control.sleep(delay).await;
            }
            None => return Ok(None),
        }
    }
    Ok(None)
}

struct EmbeddedPlatform<P> {
    network: P,
    client: CarbideApiClient,
    instrumentation: Instrumentation,
}

#[async_trait]
impl<P: AgentPlatform> AgentServicePlatform for EmbeddedPlatform<P> {
    type Network = P;

    fn network(&mut self) -> &mut P {
        &mut self.network
    }

    async fn observe(
        &mut self,
        _config: &Arc<ManagedHostNetworkConfigResponse>,
        instance: Option<Arc<InstanceMetadata>>,
        _update: &NetworkUpdate,
        status: &mut DpuNetworkStatus,
    ) -> bool {
        status.instance_config_version = instance
            .as_ref()
            .map(|instance| instance.config_version.version_string());
        status.dpu_health = self.network.health();
        true
    }

    async fn report_status(&mut self, status: DpuNetworkStatus) -> eyre::Result<bool> {
        let result = async {
            let mut client = self.client.connection().await?;
            record_network_status_on_client(&mut client, status, &self.instrumentation).await
        }
        .await;
        match result {
            Ok(()) => Ok(true),
            Err(error)
                if error
                    .downcast_ref::<tonic::Status>()
                    .is_some_and(|status| status.code() == tonic::Code::NotFound) =>
            {
                Err(error)
            }
            Err(error) => {
                tracing::debug!(%error, "DPU status report failed");
                Ok(false)
            }
        }
    }
}

/// Configures one DPU boot with a caller-provided Core transport and platform.
pub struct AgentRuntime<P> {
    platform: P,
    client: CarbideApiClient,
    interface_id: MachineInterfaceId,
    build_version: String,
    inventory: rpc::DiscoveryInfo,
}

impl<P: AgentPlatform> AgentRuntime<P> {
    pub fn new(
        platform: P,
        client: CarbideApiClient,
        interface_id: MachineInterfaceId,
        version_override: Option<String>,
        inventory: rpc::DiscoveryInfo,
    ) -> Self {
        Self {
            platform,
            client,
            interface_id,
            build_version: version_override
                .unwrap_or_else(|| carbide_version::v!(build_version).to_string()),
            inventory,
        }
    }

    async fn register(&self) -> eyre::Result<Registration> {
        let factory_mac_address = registration_factory_mac(&self.inventory)?;
        let registration = register_with_client(
            &self.client,
            DiscoveryRequest {
                machine_interface_id: Some(self.interface_id.into()),
                hardware_info: self.inventory.clone(),
                create_machine: true,
                discovery_reporter: rpc::MachineDiscoveryReporter::DpuAgent,
                reporter_version: Some(self.build_version.clone()),
            },
        )
        .await?;
        Ok(Registration {
            machine_id: DpuMachineId::try_from(registration.machine_id)?,
            factory_mac_address,
        })
    }

    /// Runs the shared agent service with the image's boot service, if configured.
    pub async fn run<F>(
        self,
        control: RunControl,
        timings: AgentTimings,
        boot_service: impl FnOnce(DpuMachineId, RunControl) -> F + Send,
    ) -> eyre::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
        P: Sync,
    {
        let control = control.child();
        let Some(identity) =
            register_boot(&control, timings.startup_retry_interval, || self.register()).await?
        else {
            return Ok(());
        };
        self.platform.registered(identity.machine_id);
        let mut tasks = JoinSet::new();
        tasks.spawn(boot_service(identity.machine_id, control.child()));
        let instrumentation = Instrumentation::noop();
        let fetcher = PeriodicConfigFetcher::new(
            PeriodicConfigFetcherConfig {
                network_config: Arc::default(),
                config_fetch_interval: timings.config_fetch_interval,
                machine_id: identity.machine_id,
                source: Arc::new(self.client.clone()),
            },
            instrumentation.clone(),
            &control,
            &mut tasks,
        )
        .await;
        let mut platform = EmbeddedPlatform {
            network: self.platform,
            client: self.client,
            instrumentation,
        };
        let outcome = AgentService {
            config_reader: &fetcher.reader(),
            identity,
            build_version: &self.build_version,
            timings,
            exit_when_removed: true,
        }
        .run(&mut platform, &control, None)
        .await;
        control.cancellation().cancel();
        tokio::join!(platform.network.stop_network(), tasks.join_all());
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use tokio::sync::oneshot;

    use super::*;
    use crate::periodic_config_fetcher::ConfigSource;

    /// Core keeps answering with the same network config, so nothing on Core's side asks for a
    /// push.
    struct UnchangedConfig(ManagedHostNetworkConfigResponse);

    #[async_trait]
    impl ConfigSource for UnchangedConfig {
        async fn fetch_sitename(&self) -> eyre::Result<Option<String>> {
            Ok(None)
        }

        async fn fetch_network_config(
            &self,
            _machine_id: DpuMachineId,
        ) -> eyre::Result<ManagedHostNetworkConfigResponse> {
            Ok(self.0.clone())
        }
    }

    /// HBN whose NVUE stops answering on the second pass, as it does while its pod is replaced.
    #[derive(Default)]
    struct RestartingHbn {
        pass: usize,
        nvue_pushes: usize,
        applied_config_lost: bool,
    }

    #[async_trait]
    impl AgentPlatform for RestartingHbn {
        async fn prepare_network(&mut self) -> eyre::Result<Option<VpcVirtualizationType>> {
            if self.pass == 2 {
                // The Linux platform forgets what it applied once NVUE stops answering.
                self.applied_config_lost = true;
                return Err(HbnUnreachable.into());
            }
            Ok(None)
        }

        async fn apply_dhcp(&mut self, _plan: &AgentNetworkPlan<'_>) -> eyre::Result<bool> {
            Ok(false)
        }

        async fn apply_nvue(&mut self, _plan: &AgentNetworkPlan<'_>) -> eyre::Result<bool> {
            self.nvue_pushes += 1;
            Ok(true)
        }

        async fn interfaces(
            &mut self,
            _plan: &AgentNetworkPlan<'_>,
        ) -> eyre::Result<Vec<forge::InstanceInterfaceStatusObservation>> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl AgentServicePlatform for RestartingHbn {
        type Network = Self;

        fn network(&mut self) -> &mut Self {
            self
        }

        async fn begin_status(&mut self, _status: &mut DpuNetworkStatus) {
            self.pass += 1;
        }

        fn take_applied_config_lost(&mut self) -> bool {
            std::mem::take(&mut self.applied_config_lost)
        }

        async fn observe(
            &mut self,
            _config: &Arc<ManagedHostNetworkConfigResponse>,
            _instance: Option<Arc<InstanceMetadata>>,
            _update: &NetworkUpdate,
            _status: &mut DpuNetworkStatus,
        ) -> bool {
            true
        }

        async fn report_status(&mut self, _status: DpuNetworkStatus) -> eyre::Result<bool> {
            Ok(true)
        }

        async fn maintain(&mut self, _iteration: &IterationObservation) -> bool {
            self.pass == 3
        }
    }

    /// The agent must outlive an HBN restart and push the same config to the new HBN, although
    /// Core's versions never change.
    #[tokio::test]
    async fn config_is_pushed_again_after_hbn_restarts() {
        let control = RunControl::default();
        let machine_id =
            DpuMachineId::from_str("fm100ds7f2c7e5i3nlho0cfq4ke3ma8chtpn49qm6j12rv63l6fa527j8c0")
                .unwrap();
        let config = ManagedHostNetworkConfigResponse {
            managed_host_config_version: "V1-T1".to_string(),
            network_virtualization_type: Some(forge::VpcVirtualizationType::Fnn.into()),
            ..Default::default()
        };
        let mut fetch_tasks = JoinSet::new();
        let fetcher = PeriodicConfigFetcher::new(
            PeriodicConfigFetcherConfig {
                network_config: Arc::default(),
                // The initial fetch is the only one this test needs.
                config_fetch_interval: Duration::from_secs(3600),
                machine_id,
                source: Arc::new(UnchangedConfig(config)),
            },
            Instrumentation::noop(),
            &control,
            &mut fetch_tasks,
        )
        .await;
        let reader = fetcher.reader();
        let service = AgentService {
            config_reader: &reader,
            identity: Registration {
                machine_id,
                factory_mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 0x01]),
            },
            build_version: "test",
            timings: AgentTimings {
                config_fetch_interval: Duration::from_secs(3600),
                active_interval: Duration::from_millis(1),
                idle_interval: Duration::from_millis(1),
                startup_retry_interval: None,
            },
            exit_when_removed: false,
        };
        let mut hbn = RestartingHbn::default();

        tokio::time::timeout(
            Duration::from_secs(10),
            service.run(&mut hbn, &control, None),
        )
        .await
        .expect("three passes should finish")
        .expect("an unreachable HBN should not stop the agent");

        assert_eq!(hbn.pass, 3);
        // First pass pushes, the second finds NVUE gone, the third pushes to the new HBN.
        assert_eq!(hbn.nvue_pushes, 2);
    }

    #[tokio::test]
    async fn cancellation_stops_registration_during_backoff() {
        let control = RunControl::default();
        let (attempted, wait_for_attempt) = oneshot::channel();
        let mut attempted = Some(attempted);
        let run = register_boot(&control, Some(Duration::from_secs(60)), || {
            attempted
                .take()
                .expect("unexpected second attempt")
                .send(())
                .unwrap();
            std::future::ready(Err(eyre::eyre!("association pending")))
        });
        let cancel = async {
            wait_for_attempt.await.unwrap();
            control.cancellation().cancel();
        };
        let (registration, ()) =
            tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(run, cancel) })
                .await
                .unwrap();
        assert!(registration.unwrap().is_none());
    }
}
