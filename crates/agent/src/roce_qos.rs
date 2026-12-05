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

//! Apply RoCE runtime QoS (`trust` / PFC / ToS) on host PF/VF netdevs via `mlnx_qos`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use ::rpc::forge as rpc;
use tokio::process::Command as TokioCommand;

/// Default trust used when clearing a previously applied RoCE config.
const CLEAR_TRUST: &str = "dscp";

/// Bound `mlnx_qos` so a stalled child cannot block the agent main loop.
const MLNX_QOS_TIMEOUT: Duration = Duration::from_secs(10);

static LAST_APPLIED: Mutex<Option<HashMap<String, Option<DesiredRoceQos>>>> = Mutex::new(None);

/// Desired RoCE runtime QoS for one netdev.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DesiredRoceQos {
    pub trust: Option<String>,
    pub pfc_mask: [u8; 8],
    pub tos: Option<u32>,
}

impl DesiredRoceQos {
    fn from_flat(config: &rpc::FlatInterfaceRoceConfig) -> Self {
        let trust = config.trust_mode.and_then(|mode| {
            match rpc::InstanceInterfaceRoceTrustMode::try_from(mode) {
                Ok(rpc::InstanceInterfaceRoceTrustMode::Dscp) => Some("dscp".to_string()),
                Ok(rpc::InstanceInterfaceRoceTrustMode::Pcp) => Some("pcp".to_string()),
                Ok(rpc::InstanceInterfaceRoceTrustMode::Unspecified) | Err(_) => None,
            }
        });
        let mut pfc_mask = [0u8; 8];
        for priority in &config.pfc_priorities {
            if *priority <= 7 {
                pfc_mask[*priority as usize] = 1;
            }
        }
        Self {
            trust,
            pfc_mask,
            tos: config.tos,
        }
    }

    fn clear_defaults() -> Self {
        Self {
            trust: Some(CLEAR_TRUST.to_string()),
            pfc_mask: [0; 8],
            tos: Some(0),
        }
    }

    fn pfc_arg(&self) -> String {
        self.pfc_mask
            .iter()
            .map(|bit| bit.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Host eswitch netdev that `mlnx_qos` programs for a flat interface.
pub(super) fn host_netdev_name(interface: &rpc::FlatInterfaceConfig) -> Option<String> {
    match interface.function_type() {
        rpc::InterfaceFunctionType::Physical => Some("pf0hpf".to_string()),
        rpc::InterfaceFunctionType::Virtual => interface
            .virtual_function_id
            .map(|id| format!("pf0vf{id}")),
    }
}

/// Builds `mlnx_qos` argv for a desired state (without the binary name).
pub(super) fn mlnx_qos_args(netdev: &str, desired: &DesiredRoceQos) -> Vec<String> {
    let mut args = vec!["-i".to_string(), netdev.to_string()];
    if let Some(trust) = &desired.trust {
        args.push("--trust".to_string());
        args.push(trust.clone());
    }
    args.push("--pfc".to_string());
    args.push(desired.pfc_arg());
    // `tos` is part of the persisted contract; mlnx_qos versions differ on a
    // dedicated flag, so non-zero values are logged at apply time instead.
    args
}

/// Reconciles RoCE QoS for admin + tenant flat interfaces.
///
/// Failures are logged and do not abort network reconcile (same posture as MTU).
pub(super) async fn ensure_for_network_config(
    network: &rpc::ManagedHostNetworkConfigResponse,
) -> eyre::Result<()> {
    let mut desired_by_dev: HashMap<String, Option<DesiredRoceQos>> = HashMap::new();

    let mut consider = |iface: &rpc::FlatInterfaceConfig| {
        let Some(netdev) = host_netdev_name(iface) else {
            return;
        };
        let desired = iface
            .interface_roce_config
            .as_ref()
            .map(DesiredRoceQos::from_flat);
        desired_by_dev.insert(netdev, desired);
    };

    if let Some(admin) = &network.admin_interface {
        consider(admin);
    }
    for iface in &network.tenant_interfaces {
        consider(iface);
    }

    apply_desired_map(desired_by_dev).await
}

async fn apply_desired_map(
    desired_by_dev: HashMap<String, Option<DesiredRoceQos>>,
) -> eyre::Result<()> {
    let (previous, first_pass) = {
        let guard = LAST_APPLIED.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(map) => (map.clone(), false),
            None => (HashMap::new(), true),
        }
    };

    let mut next = previous.clone();
    for (netdev, desired) in &desired_by_dev {
        let prev = previous.get(netdev).cloned().flatten();
        match (prev.as_ref(), desired.as_ref()) {
            (None, None) if first_pass => {
                // After restart, cache is empty but the NIC may still hold QoS
                // from before. Clear once on the first reconcile when desired
                // is absent; later passes treat absence as a no-op.
                if let Err(err) = apply_mlnx_qos(netdev, &DesiredRoceQos::clear_defaults()).await {
                    tracing::error!(
                        interface_name = %netdev,
                        error = %err,
                        "Failed to clear RoCE runtime QoS via mlnx_qos after agent start"
                    );
                    continue;
                }
                next.insert(netdev.clone(), None);
            }
            (None, None) => {
                // Unchanged absence — do not thrash QoS.
            }
            (Some(p), Some(d)) if p == d => {
                // Already applied.
            }
            (_, Some(d)) => {
                if let Err(err) = apply_mlnx_qos(netdev, d).await {
                    tracing::error!(
                        interface_name = %netdev,
                        error = %err,
                        "Failed to apply RoCE runtime QoS via mlnx_qos"
                    );
                    continue;
                }
                if d.tos.is_some_and(|tos| tos != 0) {
                    tracing::debug!(
                        interface_name = %netdev,
                        tos = d.tos,
                        "RoCE ToS stored in desired state; mlnx_qos trust/PFC applied"
                    );
                }
                next.insert(netdev.clone(), Some(d.clone()));
            }
            (Some(_), None) => {
                if let Err(err) = apply_mlnx_qos(netdev, &DesiredRoceQos::clear_defaults()).await {
                    tracing::error!(
                        interface_name = %netdev,
                        error = %err,
                        "Failed to clear RoCE runtime QoS via mlnx_qos"
                    );
                    continue;
                }
                next.insert(netdev.clone(), None);
            }
        }
    }

    // Drop tracking for netdevs no longer present so a later reappear reapplies.
    next.retain(|dev, _| desired_by_dev.contains_key(dev));

    let mut guard = LAST_APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(next);
    Ok(())
}

async fn apply_mlnx_qos(netdev: &str, desired: &DesiredRoceQos) -> eyre::Result<()> {
    let args = mlnx_qos_args(netdev, desired);
    let mut cmd = TokioCommand::new("mlnx_qos");
    cmd.args(&args);
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(MLNX_QOS_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            eyre::eyre!(
                "mlnx_qos timed out after {}s for {}",
                MLNX_QOS_TIMEOUT.as_secs(),
                netdev
            )
        })??;
    if out.status.success() {
        tracing::info!(
            interface_name = %netdev,
            trust = ?desired.trust,
            pfc = %desired.pfc_arg(),
            "Applied RoCE runtime QoS via mlnx_qos"
        );
        Ok(())
    } else {
        tracing::debug!(
            command = %super::pretty_cmd(cmd.as_std()),
            stderr = %String::from_utf8_lossy(&out.stderr),
            "mlnx_qos apply failed"
        );
        Err(eyre::eyre!(
            "{} for cmd '{}'",
            out.status,
            super::pretty_cmd(cmd.as_std())
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carbide_test_support::value_scenarios;

    #[test]
    fn host_netdev_name_maps_pf_and_vf() {
        let pf = rpc::FlatInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Physical as i32,
            ..Default::default()
        };
        assert_eq!(host_netdev_name(&pf).as_deref(), Some("pf0hpf"));

        let mut vf = rpc::FlatInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Virtual as i32,
            virtual_function_id: Some(4),
            ..Default::default()
        };
        assert_eq!(host_netdev_name(&vf).as_deref(), Some("pf0vf4"));

        vf.virtual_function_id = None;
        assert!(host_netdev_name(&vf).is_none());
    }

    #[test]
    fn desired_from_flat_builds_pfc_mask_and_trust() {
        let config = rpc::FlatInterfaceRoceConfig {
            trust_mode: Some(rpc::InstanceInterfaceRoceTrustMode::Dscp as i32),
            pfc_priorities: vec![3],
            tos: Some(0),
        };
        let desired = DesiredRoceQos::from_flat(&config);
        assert_eq!(desired.trust.as_deref(), Some("dscp"));
        assert_eq!(desired.pfc_mask, [0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(desired.tos, Some(0));
    }

    #[test]
    fn mlnx_qos_args_include_trust_and_pfc() {
        value_scenarios!(
            run = |desired: DesiredRoceQos| mlnx_qos_args("pf0hpf", &desired);
            "dscp with pfc 3" {
                DesiredRoceQos {
                    trust: Some("dscp".into()),
                    pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
                    tos: Some(0),
                } => vec![
                    "-i".into(),
                    "pf0hpf".into(),
                    "--trust".into(),
                    "dscp".into(),
                    "--pfc".into(),
                    "0,0,0,1,0,0,0,0".into(),
                ]
            }
            "pcp clear pfc" {
                DesiredRoceQos {
                    trust: Some("pcp".into()),
                    pfc_mask: [0; 8],
                    tos: None,
                } => vec![
                    "-i".into(),
                    "pf0hpf".into(),
                    "--trust".into(),
                    "pcp".into(),
                    "--pfc".into(),
                    "0,0,0,0,0,0,0,0".into(),
                ]
            }
        );
    }
}
