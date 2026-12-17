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
use std::sync::Arc;

use async_trait::async_trait;
use carbide_network::virtualization::VpcVirtualizationType;
use mac_address::MacAddress;
use rpc::forge::{self, DpuNetworkStatus, ManagedHostNetworkConfigResponse};

use crate::main_loop::{
    CurrentNetworkVersion, ack_network_config_update, effective_virtualization_type,
    ipv6_unicast_health_enabled, require_dhcp_before_ipv6_only_network_update,
    set_astra_config_status,
};
use crate::periodic_config_fetcher::{InstanceMetadata, PeriodicConfigFetcherReader};

/// OS inputs and effects for the DPU agent's network reconciliation.
#[async_trait]
pub(super) trait AgentPlatform: Send {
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

    /// Applies port-scoped RoCE trust/PFC on physical uplinks (`p0`/`p1`).
    async fn ensure_roce_qos(
        &mut self,
        _conf: &ManagedHostNetworkConfigResponse,
    ) -> eyre::Result<()> {
        Ok(())
    }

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
}

/// Inputs to the agent's network planners.
pub(super) struct AgentNetworkPlan<'a> {
    pub(super) desired: &'a ManagedHostNetworkConfigResponse,
    pub(super) factory_mac: MacAddress,
    pub(super) virtualization_type: VpcVirtualizationType,
    pub(super) supplemental_config: Option<String>,
}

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
    factory_mac: MacAddress,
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
        factory_mac,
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
                if let Err(err) = platform.ensure_roce_qos(conf).await {
                    tracing::error!(error = format!("{err:#}"), "Applying RoCE uplink QoS");
                    status.network_config_error = Some(err.to_string());
                } else if platform.restart_ovs(conf, status).await {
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
