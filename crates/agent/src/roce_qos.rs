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

//! Helpers for Interface `roceConfig` desired-state parsing and future
//! `mlnx_qos` argv construction.
//!
//! NIC apply is intentionally deferred: this release stores `roceConfig` only.
//! Do not call `mlnx_qos` from the agent main loop until a reviewed apply path
//! targets the correct netdevs (not eSwitch representors such as `pf0hpf` /
//! `pf0vfN`) and avoids first-pass clear blasts on unmanaged interfaces.

#![allow(dead_code)] // store-only release: helpers retained for tests / future apply

use ::rpc::forge as rpc;

/// Desired RoCE runtime QoS for one netdev.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct DesiredRoceQos {
    pub trust: Option<String>,
    pub pfc_mask: [u8; 8],
    pub tos: Option<u32>,
}

impl DesiredRoceQos {
    fn from_flat(config: &rpc::FlatInterfaceRoceConfig) -> Self {
        let trust =
            config
                .trust_mode
                .and_then(
                    |mode| match rpc::InstanceInterfaceRoceTrustMode::try_from(mode) {
                        Ok(rpc::InstanceInterfaceRoceTrustMode::Dscp) => Some("dscp".to_string()),
                        Ok(rpc::InstanceInterfaceRoceTrustMode::Pcp) => Some("pcp".to_string()),
                        Ok(rpc::InstanceInterfaceRoceTrustMode::Unspecified) | Err(_) => None,
                    },
                );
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

    fn pfc_arg(&self) -> String {
        self.pfc_mask
            .iter()
            .map(|bit| bit.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Host eswitch netdev name historically associated with a flat interface.
///
/// Kept for unit coverage of PF/VF naming; not used for NIC apply in this
/// release because representors are not valid `mlnx_qos` targets on BlueField.
pub(super) fn host_netdev_name(interface: &rpc::FlatInterfaceConfig) -> Option<String> {
    match interface.function_type() {
        rpc::InterfaceFunctionType::Physical => Some("pf0hpf".to_string()),
        rpc::InterfaceFunctionType::Virtual => {
            interface.virtual_function_id.map(|id| format!("pf0vf{id}"))
        }
    }
}

/// Builds `mlnx_qos` argv for a desired state (without the binary name).
///
/// Retained for future apply work and unit tests. `tos` remains part of the
/// persisted contract; `mlnx_qos` versions differ on a dedicated flag, so it is
/// omitted from argv.
pub(super) fn mlnx_qos_args(netdev: &str, desired: &DesiredRoceQos) -> Vec<String> {
    let mut args = vec!["-i".to_string(), netdev.to_string()];
    if let Some(trust) = &desired.trust {
        args.push("--trust".to_string());
        args.push(trust.clone());
    }
    args.push("--pfc".to_string());
    args.push(desired.pfc_arg());
    args
}

/// Store-only release: do not program NIC QoS from `roceConfig`.
///
/// Kept as an explicit no-op entry point so callers do not reintroduce apply
/// during network reconcile without revisiting the representor / first-pass
/// clear review findings.
pub(super) async fn ensure_for_network_config(
    _network: &rpc::ManagedHostNetworkConfigResponse,
) -> eyre::Result<()> {
    Ok(())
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

    #[tokio::test]
    async fn ensure_for_network_config_is_noop() {
        let network = rpc::ManagedHostNetworkConfigResponse::default();
        ensure_for_network_config(&network).await.unwrap();
    }
}
