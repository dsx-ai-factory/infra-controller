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

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use super::{make_classified_alert, passed, probe_ids};

pub(crate) const CONTAINERIZED_SYSFS_NETWORK_DIR: &str = "/host-sys/class/net";
pub(crate) const DPU_OS_SYSFS_NETWORK_DIR: &str = "/sys/class/net";
const EXPECTED_FABRIC_PLANE_PORTS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortState {
    Up,
    Down,
    Unavailable,
}

struct PlanePort {
    logical_ifname: String,
    netdev: Option<String>,
}

pub(crate) async fn check(
    hr: &mut health_report::HealthReport,
    expected: &[rpc::forge::AstraMultiplaneInterface],
    sysfs_network_dir: &Path,
) {
    let unique_expected = expected
        .iter()
        .map(|port| port.logical_ifname.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    if expected.len() != EXPECTED_FABRIC_PLANE_PORTS
        || unique_expected != EXPECTED_FABRIC_PLANE_PORTS
    {
        record_check_failure(
            hr,
            format!(
                "Expected {EXPECTED_FABRIC_PLANE_PORTS} distinct DPU fabric plane ports, found {} entries ({unique_expected} distinct)",
                expected.len()
            ),
        );
        return;
    }

    let links = match crate::astra_xplane::load_mapping().await {
        Ok(links) => links,
        Err(error) => {
            record_check_failure(
                hr,
                format!("Failed to load DPU fabric plane port mapping: {error:#}"),
            );
            return;
        }
    };

    let (ports, mapping_errors) = resolve_ports(expected, &links);
    record_health(hr, sysfs_network_dir, &ports, &mapping_errors);
}

fn resolve_ports(
    expected: &[rpc::forge::AstraMultiplaneInterface],
    links: &[rtnetlink::packet_route::link::LinkMessage],
) -> (Vec<PlanePort>, Vec<String>) {
    let mut mapping_errors = Vec::new();
    let ports = expected
        .iter()
        .map(|port| {
            let netdev = match crate::astra_xplane::resolve_netdev(&port.logical_ifname, links) {
                Ok(netdev) => Some(netdev),
                Err(error) => {
                    mapping_errors.push(format!("{}: {error}", port.logical_ifname));
                    None
                }
            };
            PlanePort {
                logical_ifname: port.logical_ifname.clone(),
                netdev,
            }
        })
        .collect::<Vec<_>>();

    (ports, mapping_errors)
}

fn record_health(
    hr: &mut health_report::HealthReport,
    sysfs_network_dir: &Path,
    ports: &[PlanePort],
    mapping_errors: &[String],
) {
    match sysfs_network_dir.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            record_check_failure(
                hr,
                format!(
                    "Failed to inspect DPU fabric plane ports at {}: directory does not exist",
                    sysfs_network_dir.display()
                ),
            );
            return;
        }
        Err(error) => {
            record_check_failure(
                hr,
                format!(
                    "Failed to inspect DPU fabric plane ports at {}: {error}",
                    sysfs_network_dir.display()
                ),
            );
            return;
        }
    }

    if mapping_errors.is_empty() {
        passed(hr, probe_ids::DpuFabricPlanePortCheck.clone(), None);
    } else {
        record_check_failure(
            hr,
            format!(
                "Failed to map expected DPU fabric plane ports: {}",
                mapping_errors.join("; ")
            ),
        );
    }

    for port in ports {
        let (carrier, operational) = match &port.netdev {
            Some(netdev) => (
                read_carrier(&sysfs_network_dir.join(netdev).join("carrier")),
                read_operational_state(&sysfs_network_dir.join(netdev).join("operstate")),
            ),
            None => (PortState::Unavailable, PortState::Unavailable),
        };
        let target = port_target(port);

        if carrier == PortState::Up && operational == PortState::Up {
            passed(hr, probe_ids::DpuFabricPlanePortDown.clone(), Some(target));
        } else {
            hr.alerts.push(make_classified_alert(
                probe_ids::DpuFabricPlanePortDown.clone(),
                Some(target.clone()),
                format!(
                    "DPU fabric plane port {target} is down (carrier: {}, operational: {})",
                    display_state(carrier),
                    display_state(operational),
                ),
                vec![],
            ));
        }
    }
}

fn record_check_failure(hr: &mut health_report::HealthReport, message: String) {
    hr.alerts.push(make_classified_alert(
        probe_ids::DpuFabricPlanePortCheck.clone(),
        None,
        message,
        vec![],
    ));
}

fn read_carrier(path: &Path) -> PortState {
    match fs::read_to_string(path).as_deref().map(str::trim) {
        Ok("1") => PortState::Up,
        Ok("0") => PortState::Down,
        Ok(_) | Err(_) => PortState::Unavailable,
    }
}

fn read_operational_state(path: &Path) -> PortState {
    match fs::read_to_string(path).as_deref().map(str::trim) {
        Ok("up") => PortState::Up,
        Ok("down" | "dormant" | "lowerlayerdown" | "notpresent" | "testing" | "unknown") => {
            PortState::Down
        }
        Ok(_) | Err(_) => PortState::Unavailable,
    }
}

fn port_target(port: &PlanePort) -> String {
    match &port.netdev {
        Some(netdev) => format!("{} ({netdev})", port.logical_ifname),
        None => format!("{} (netdev unavailable)", port.logical_ifname),
    }
}

fn display_state(state: PortState) -> &'static str {
    match state {
        PortState::Up => "up",
        PortState::Down => "down",
        PortState::Unavailable => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};
    use health_report::{HealthProbeAlert, HealthProbeId, HealthProbeSuccess, HealthReport};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn records_fabric_plane_port_health() {
        struct Input {
            carrier: Option<&'static str>,
            operational: Option<&'static str>,
        }

        let target = "eth_r0_p0 (A3p0)";
        let check_success = HealthProbeSuccess {
            id: probe_id("DpuFabricPlanePortCheck"),
            target: None,
        };
        let port_success = HealthProbeSuccess {
            id: probe_id("DpuFabricPlanePortDown"),
            target: Some(target.to_string()),
        };
        check_values(
            [
                Check {
                    scenario: "healthy",
                    input: Input {
                        carrier: Some("1\n"),
                        operational: Some("up\n"),
                    },
                    expect: (vec![check_success.clone(), port_success], vec![]),
                },
                Check {
                    scenario: "carrier down",
                    input: Input {
                        carrier: Some("0\n"),
                        operational: Some("up\n"),
                    },
                    expect: (
                        vec![check_success.clone()],
                        vec![port_alert(target, "down", "up")],
                    ),
                },
                Check {
                    scenario: "operational down",
                    input: Input {
                        carrier: Some("1\n"),
                        operational: Some("down\n"),
                    },
                    expect: (
                        vec![check_success.clone()],
                        vec![port_alert(target, "up", "down")],
                    ),
                },
                Check {
                    scenario: "missing port",
                    input: Input {
                        carrier: None,
                        operational: None,
                    },
                    expect: (
                        vec![check_success.clone()],
                        vec![port_alert(target, "unavailable", "unavailable")],
                    ),
                },
                Check {
                    scenario: "half-reported port",
                    input: Input {
                        carrier: Some("1\n"),
                        operational: None,
                    },
                    expect: (
                        vec![check_success.clone()],
                        vec![port_alert(target, "up", "unavailable")],
                    ),
                },
                Check {
                    scenario: "unexpected carrier value",
                    input: Input {
                        carrier: Some("unexpected\n"),
                        operational: Some("up\n"),
                    },
                    expect: (
                        vec![check_success],
                        vec![port_alert(target, "unavailable", "up")],
                    ),
                },
            ],
            |input| {
                let tempdir = TempDir::new().unwrap();
                let port_dir = tempdir.path().join("A3p0");
                if input.carrier.is_some() || input.operational.is_some() {
                    fs::create_dir(&port_dir).unwrap();
                }
                if let Some(carrier) = input.carrier {
                    fs::write(port_dir.join("carrier"), carrier).unwrap();
                }
                if let Some(operational) = input.operational {
                    fs::write(port_dir.join("operstate"), operational).unwrap();
                }
                let mut report = HealthReport::empty(HealthReport::DPU_AGENT_SOURCE.to_string());
                record_health(&mut report, tempdir.path(), &[plane_port()], &[]);
                (report.successes, report.alerts)
            },
        );
    }

    #[test]
    fn reports_an_unreachable_sysfs_source() {
        let tempdir = TempDir::new().unwrap();
        let missing = tempdir.path().join("missing");
        let mut report = HealthReport::empty(HealthReport::DPU_AGENT_SOURCE.to_string());
        record_health(&mut report, &missing, &[plane_port()], &[]);

        assert!(report.successes.is_empty());
        assert_eq!(report.alerts.len(), 1);
        let alert = &report.alerts[0];
        assert_eq!(alert.id, probe_id("DpuFabricPlanePortCheck"));
        assert_eq!(alert.target, None);
        assert!(alert.classifications.is_empty());
        assert!(
            alert
                .message
                .starts_with("Failed to inspect DPU fabric plane ports at ")
        );
    }

    #[tokio::test]
    async fn rejects_an_incomplete_expected_port_set() {
        let mut report = HealthReport::empty(HealthReport::DPU_AGENT_SOURCE.to_string());
        check(
            &mut report,
            &[rpc::forge::AstraMultiplaneInterface {
                logical_ifname: "eth_r0_p0".to_string(),
                ..Default::default()
            }],
            Path::new("/unused"),
        )
        .await;

        assert_eq!(
            report.alerts,
            vec![HealthProbeAlert {
                id: probe_id("DpuFabricPlanePortCheck"),
                target: None,
                in_alert_since: None,
                message:
                    "Expected 32 distinct DPU fabric plane ports, found 1 entries (1 distinct)"
                        .to_string(),
                tenant_message: None,
                classifications: vec![],
            }]
        );
    }

    #[test]
    fn reports_a_port_mapping_error() {
        let expected = [expected_port("eth_r0_p0")];
        let (ports, mapping_errors) = resolve_ports(&expected, &[]);
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].netdev, None);
        assert_eq!(
            mapping_errors,
            vec!["eth_r0_p0: no netdev owns logical interface eth_r0_p0"]
        );

        let tempdir = TempDir::new().unwrap();
        let mut report = HealthReport::empty(HealthReport::DPU_AGENT_SOURCE.to_string());
        record_health(&mut report, tempdir.path(), &ports, &mapping_errors);

        assert!(report.successes.is_empty());
        assert_eq!(
            report.alerts,
            vec![
                HealthProbeAlert {
                    id: probe_id("DpuFabricPlanePortCheck"),
                    target: None,
                    in_alert_since: None,
                    message: "Failed to map expected DPU fabric plane ports: eth_r0_p0: no netdev owns logical interface eth_r0_p0".to_string(),
                    tenant_message: None,
                    classifications: vec![],
                },
                port_alert(
                    "eth_r0_p0 (netdev unavailable)",
                    "unavailable",
                    "unavailable",
                ),
            ]
        );
    }

    fn plane_port() -> PlanePort {
        PlanePort {
            logical_ifname: "eth_r0_p0".to_string(),
            netdev: Some("A3p0".to_string()),
        }
    }

    fn port_alert(target: &str, carrier: &str, operational: &str) -> HealthProbeAlert {
        HealthProbeAlert {
            id: probe_id("DpuFabricPlanePortDown"),
            target: Some(target.to_string()),
            in_alert_since: None,
            message: format!(
                "DPU fabric plane port {target} is down (carrier: {carrier}, operational: {operational})"
            ),
            tenant_message: None,
            classifications: vec![],
        }
    }

    fn expected_port(logical_ifname: &str) -> rpc::forge::AstraMultiplaneInterface {
        rpc::forge::AstraMultiplaneInterface {
            logical_ifname: logical_ifname.to_string(),
            ..Default::default()
        }
    }

    fn probe_id(id: &str) -> HealthProbeId {
        id.parse().unwrap()
    }
}
