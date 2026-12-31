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

use std::num::NonZeroUsize;
use std::str::FromStr;
use std::sync::Arc;

use carbide_utils::none_if_empty::NoneIfEmpty;
use carbide_uuid::nvlink::NvLinkFabricId;
use carbide_uuid::rack::RackId;
use mac_address::MacAddress;
use nv_redfish::bmc_http::reqwest::Client as ReqwestClient;
use url::Url;

use crate::HealthError;
use crate::bmc::{BmcClient, BmcInstrumentation, CredentialProvider, bmc_latency_endpoint_labels};
use crate::config::{StaticBmcEndpoint, StaticSwitchEndpointRole};
use crate::endpoint::{
    BmcAddr, BmcEndpoint, BoxFuture, EndpointMetadata, EndpointSnapshot, EndpointSource,
    InventorySnapshot, MachineData, PowerShelfData, SharedSystemUuid, SwitchData,
    SwitchEndpointRole, SwitchLogCheckpointIdentity,
};

fn parse_static_nvlink_domain_uuid(
    value: Option<&str>,
    endpoint_kind: &str,
    rack_id: Option<&str>,
) -> Option<NvLinkFabricId> {
    value.and_then(|value| match NvLinkFabricId::from_str(value) {
        Ok(domain_uuid) => Some(domain_uuid),
        Err(error) => {
            tracing::warn!(
                ?error,
                nvlink_domain_uuid = ?value,
                rack_id = rack_id.map(tracing::field::display),
                "Invalid {endpoint_kind}.nvlink_domain_uuid in static endpoint config"
            );

            None
        }
    })
}

pub struct StaticEndpointSource {
    endpoints: Vec<Arc<BmcEndpoint>>,
}

impl StaticEndpointSource {
    pub fn new(endpoints: Vec<BmcEndpoint>) -> Self {
        Self {
            endpoints: endpoints.into_iter().map(Arc::new).collect(),
        }
    }

    /// Builds static endpoints using the supplied shared credential provider.
    /// Builds clients using the supplied Event and optional latency destinations.
    /// Retain their providers until the source and its clients stop.
    pub fn from_config(
        configs: &[StaticBmcEndpoint],
        reqwest: &ReqwestClient,
        proxy_url: Option<&Url>,
        cache_size: usize,
        instrumentation: BmcInstrumentation,
        credential_provider: Arc<dyn CredentialProvider>,
    ) -> Self {
        Self::from_config_with_request_concurrency(
            configs,
            reqwest,
            proxy_url,
            cache_size,
            NonZeroUsize::MIN,
            instrumentation,
            credential_provider,
        )
    }

    pub(crate) fn from_config_with_request_concurrency(
        configs: &[StaticBmcEndpoint],
        reqwest: &ReqwestClient,
        proxy_url: Option<&Url>,
        cache_size: usize,
        bmc_request_concurrency: NonZeroUsize,
        instrumentation: BmcInstrumentation,
        credential_provider: Arc<dyn CredentialProvider>,
    ) -> Self {
        let mut endpoints = Vec::with_capacity(configs.len());
        for cfg in configs {
            let mac = match MacAddress::from_str(&cfg.mac) {
                Ok(mac) => mac,
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        bmc_mac_address = ?cfg.mac,
                        rack_id = cfg.rack_id.as_deref().map(tracing::field::display),
                        "Invalid MAC in static endpoint config"
                    );
                    continue;
                }
            };

            let metadata = if let Some(power_shelf) = &cfg.power_shelf {
                let id = power_shelf.id.as_ref().and_then(|id| match id.parse() {
                    Ok(id) => Some(id),
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            power_shelf_id = ?id,
                            rack_id = cfg.rack_id.as_deref().map(tracing::field::display),
                            "Invalid power_shelf.id in static endpoint config"
                        );
                        None
                    }
                });
                let serial = power_shelf.serial.clone();
                let nvlink_domain_uuid = parse_static_nvlink_domain_uuid(
                    power_shelf.nvlink_domain_uuid.as_deref(),
                    "power_shelf",
                    cfg.rack_id.as_deref(),
                )
                .filter(|domain_uuid| domain_uuid != &NvLinkFabricId::nil());

                Some(EndpointMetadata::PowerShelf(PowerShelfData {
                    id,
                    serial,
                    nvlink_domain_uuid,
                }))
            } else if let Some(switch) = &cfg.switch {
                let id = switch.id.as_ref().and_then(|id| match id.parse() {
                    Ok(id) => Some(id),
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            switch_id = ?id,
                            rack_id = cfg.rack_id.as_deref().map(tracing::field::display),
                            "Invalid switch.id in static endpoint config"
                        );
                        None
                    }
                });
                let serial = switch
                    .serial
                    .clone()
                    .or_else(|| switch.id.clone())
                    .unwrap_or_else(|| cfg.mac.clone());

                let nvlink_domain_uuid = parse_static_nvlink_domain_uuid(
                    switch.nvlink_domain_uuid.as_deref(),
                    "switch",
                    cfg.rack_id.as_deref(),
                )
                .filter(|domain_uuid| domain_uuid != &NvLinkFabricId::nil());

                let endpoint_role = match switch.endpoint_role {
                    StaticSwitchEndpointRole::Bmc => SwitchEndpointRole::Bmc,
                    StaticSwitchEndpointRole::Host => SwitchEndpointRole::Host,
                };

                let nmxc_enabled = switch.nmxc_enabled.unwrap_or(switch.is_primary);
                let nmxt_enabled = switch.nmxt_enabled.unwrap_or(switch.is_primary);

                Some(EndpointMetadata::Switch(SwitchData {
                    log_checkpoint_identity: switch
                        .serial
                        .is_none()
                        .then_some(SwitchLogCheckpointIdentity::StaticSerialFallback),
                    id,
                    serial: Some(serial),
                    slot_number: switch.slot_number,
                    tray_index: switch.tray_index,
                    nvlink_domain_uuid,
                    endpoint_role,
                    is_primary: switch.is_primary,
                    nmxc_enabled,
                    nmxt_enabled,
                }))
            } else if let Some(machine) = &cfg.machine {
                let machine_id = machine.id.as_deref().and_then(|id| match id.parse() {
                    Ok(machine_id) => Some(machine_id),
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            ?id,
                            rack_id = cfg.rack_id.as_deref().map(tracing::field::display),
                            "Invalid machine.id in static endpoint config"
                        );

                        None
                    }
                });

                let nvlink_domain_uuid = parse_static_nvlink_domain_uuid(
                    machine.nvlink_domain_uuid.as_deref(),
                    "machine",
                    cfg.rack_id.as_deref(),
                );

                let driver_version = machine
                    .driver_version
                    .as_deref()
                    .map(str::trim)
                    .none_if_empty()
                    .map(str::to_string);

                Some(EndpointMetadata::Machine(MachineData {
                    machine_id,
                    machine_serial: machine.serial.clone(),
                    system_uuid: SharedSystemUuid::default(),
                    slot_number: machine.slot_number,
                    tray_index: machine.tray_index,
                    nvlink_domain_uuid,
                    driver_version,
                }))
            } else {
                None
            };

            let addr = BmcAddr {
                ip: cfg.ip,
                port: cfg.port,
                mac: Some(mac),
            };
            let rack_id = cfg.rack_id.as_ref().map(|id| RackId::new(id.as_str()));
            let bmc_instrumentation = instrumentation.for_endpoint(bmc_latency_endpoint_labels(
                metadata.as_ref(),
                rack_id.as_ref(),
            ));
            let bmc = match BmcClient::new(
                reqwest.clone(),
                addr.clone(),
                credential_provider.clone(),
                proxy_url.cloned(),
                cache_size,
                bmc_request_concurrency,
                bmc_instrumentation,
            ) {
                Ok(client) => Arc::new(client),
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        bmc_address = ?addr,
                        rack_id = rack_id.as_ref().map(tracing::field::display),
                        "Failed to construct BmcClient for static endpoint"
                    );
                    continue;
                }
            };
            let endpoint = BmcEndpoint {
                addr,
                metadata,
                rack_id,
                labels: cfg.labels.clone(),
                periodic_logs: cfg.periodic_logs,
                bmc,
            };
            endpoints.push(Arc::new(endpoint));
        }

        Self { endpoints }
    }
}

impl EndpointSource for StaticEndpointSource {
    fn fetch_bmc_hosts<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Arc<BmcEndpoint>>, HealthError>> {
        Box::pin(async move { Ok(self.endpoints.clone()) })
    }
}

pub struct CompositeEndpointSource {
    sources: Vec<Arc<dyn EndpointSource>>,
}

impl CompositeEndpointSource {
    pub fn new(sources: Vec<Arc<dyn EndpointSource>>) -> Self {
        Self { sources }
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

impl EndpointSource for CompositeEndpointSource {
    fn fetch_bmc_hosts<'a>(&'a self) -> BoxFuture<'a, Result<Vec<Arc<BmcEndpoint>>, HealthError>> {
        Box::pin(async move {
            let mut all = Vec::new();

            for src in &self.sources {
                let mut endpoints = src.fetch_bmc_hosts().await?;
                all.append(&mut endpoints);
            }

            Ok(all)
        })
    }

    fn fetch_snapshot<'a>(&'a self) -> BoxFuture<'a, Result<EndpointSnapshot, HealthError>> {
        Box::pin(async move {
            let mut endpoints = Vec::new();
            let mut components = Vec::new();
            let mut racks = Vec::new();
            let mut authoritative_source_found = false;
            let mut inventory_error = None;

            for source in &self.sources {
                let snapshot = source.fetch_snapshot().await?;
                endpoints.extend(snapshot.endpoints);

                match snapshot.inventory {
                    Ok(Some(mut snapshot)) => {
                        authoritative_source_found = true;
                        racks.append(&mut snapshot.racks);
                        components.append(&mut snapshot.components);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        authoritative_source_found = true;
                        if inventory_error.is_none() {
                            inventory_error = Some(error);
                        }
                    }
                }
            }

            let inventory =
                match inventory_error {
                    Some(error) => Err(error),
                    None => Ok(authoritative_source_found
                        .then_some(InventorySnapshot { racks, components })),
                };

            Ok(EndpointSnapshot {
                endpoints,
                inventory,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use carbide_uuid::power_shelf::{PowerShelfIdSource, PowerShelfType};
    use carbide_uuid::switch::{SwitchIdSource, SwitchType};
    use figment::Figment;
    use figment::providers::{Format, Toml};
    use nv_redfish::bmc_http::reqwest::ClientParams as ReqwestClientParams;

    use super::*;
    use crate::config::{
        StaticBmcEndpoint, StaticMachineEndpoint, StaticPowerShelfEndpoint, StaticSwitchEndpoint,
        StaticSwitchEndpointRole,
    };
    use crate::endpoint::ComponentInventory;
    use crate::metrics::MetricsManager;
    use crate::sink::{
        CollectorEvent, DataSink, EventContext, HealthReport, HealthReportSuccess,
        HealthReportTarget, Probe, PrometheusSink, ReportSource,
    };

    fn reqwest() -> ReqwestClient {
        ReqwestClient::with_params(ReqwestClientParams::new().accept_invalid_certs(true))
            .expect("reqwest client builds")
    }

    fn test_switch_id(label: &str) -> carbide_uuid::switch::SwitchId {
        let mut hash = [0u8; 32];
        let bytes = label.as_bytes();
        hash[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        carbide_uuid::switch::SwitchId::new(SwitchIdSource::Tpm, hash, SwitchType::NvLink)
    }

    fn test_power_shelf_id(label: &str) -> carbide_uuid::power_shelf::PowerShelfId {
        let mut hash = [0u8; 32];
        let bytes = label.as_bytes();
        hash[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        carbide_uuid::power_shelf::PowerShelfId::new(
            PowerShelfIdSource::ProductBoardChassisSerial,
            hash,
            PowerShelfType::Rack,
        )
    }

    fn test_credentials() -> Arc<dyn CredentialProvider> {
        Arc::new(crate::bmc::FixedCredentialProvider::new(
            crate::endpoint::BmcCredentials::UsernamePassword {
                username: "admin".into(),
                password: Some("pass".into()),
            },
        ))
    }

    fn ip(addr: &str) -> std::net::IpAddr {
        addr.parse().unwrap()
    }

    #[tokio::test]
    async fn test_static_endpoint_source_filters_invalid_mac() {
        let configs = vec![
            StaticBmcEndpoint {
                ip: ip("10.0.0.1"),
                port: Some(443),
                mac: "00:11:22:33:44:55".to_string(),
                credentials_profile: None,
                machine: None,
                power_shelf: None,
                switch: None,
                rack_id: None,
                labels: Default::default(),
                periodic_logs: false,
            },
            StaticBmcEndpoint {
                ip: ip("10.0.0.2"),
                port: Some(443),
                mac: "not-a-mac".to_string(),
                credentials_profile: None,
                machine: None,
                power_shelf: None,
                switch: None,
                rack_id: None,
                labels: Default::default(),
                periodic_logs: false,
            },
        ];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.expect("fetch should work");

        assert_eq!(endpoints.len(), 1);
        assert_eq!(
            endpoints[0].addr.mac,
            Some(MacAddress::from_str("00:11:22:33:44:55").unwrap())
        );
    }

    #[tokio::test]
    async fn test_static_endpoint_with_switch_serial_sets_metadata() {
        let switch_id = test_switch_id("switch-a");
        let nvlink_domain_uuid = NvLinkFabricId::new();

        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.1.1"),
            port: Some(443),
            mac: "11:22:33:44:55:66".to_string(),
            credentials_profile: None,
            machine: None,
            power_shelf: None,
            switch: Some(StaticSwitchEndpoint {
                id: Some(switch_id.to_string()),
                serial: Some("SN-001".to_string()),
                slot_number: Some(7),
                tray_index: Some(3),
                nvlink_domain_uuid: Some(nvlink_domain_uuid.to_string()),
                endpoint_role: StaticSwitchEndpointRole::Host,
                is_primary: true,
                nmxc_enabled: None,
                nmxt_enabled: None,
            }),
            rack_id: None,
            labels: Default::default(),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        match &endpoints[0].metadata {
            Some(EndpointMetadata::Switch(s)) => {
                assert_eq!(s.id, Some(switch_id));
                assert_eq!(s.serial.as_deref(), Some("SN-001"));
                assert_eq!(s.slot_number, Some(7));
                assert_eq!(s.tray_index, Some(3));
                assert_eq!(s.nvlink_domain_uuid, Some(nvlink_domain_uuid));
                assert_eq!(s.endpoint_role, SwitchEndpointRole::Host);
                assert!(s.is_primary);
                assert!(s.nmxc_enabled);
                assert!(s.nmxt_enabled);
            }
            other => panic!("expected Switch metadata, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn component_health_requires_a_real_static_switch_identity() {
        let switch_id = test_switch_id("switch-a").to_string();
        let typed_id = format!("id = '{switch_id}'");

        let cases = [
            ("id = 'bad-id'", "bad-id", None),
            ("id = 'bad-id', serial = 'SN-001'", "SN-001", Some("SN-001")),
            (
                typed_id.as_str(),
                switch_id.as_str(),
                Some(switch_id.as_str()),
            ),
        ];

        let report = CollectorEvent::HealthReport(Arc::new(HealthReport {
            source: ReportSource::BmcSensors,
            target: Some(HealthReportTarget::Switch),
            observed_at: chrono::DateTime::from_timestamp_secs(100),
            successes: vec![HealthReportSuccess {
                probe_id: Probe::Sensor,
                target: None,
                attribution: None,
            }],
            alerts: Vec::new(),
        }));

        for (switch, legacy_identity, expected_uid) in cases {
            let input = format!(
                "ip = '192.0.2.1'\nmac = '00:11:22:33:44:55'\nrack_id = 'rack-1'\n\
                 switch = {{ endpoint_role = 'bmc', {switch} }}"
            );

            let config: StaticBmcEndpoint = Figment::new()
                .merge(Toml::string(&input))
                .extract()
                .unwrap();

            let source = StaticEndpointSource::from_config(
                &[config],
                &reqwest(),
                None,
                10,
                crate::bmc::BmcInstrumentation::new(
                    carbide_instrument::Instrumentation::noop(),
                    None,
                ),
                test_credentials(),
            );

            let endpoints = source.fetch_bmc_hosts().await.unwrap();

            let [endpoint] = endpoints.as_slice() else {
                panic!("expected one static switch endpoint for {switch}");
            };

            let context = EventContext::from_endpoint(endpoint, "sensor_collector");
            let manager = Arc::new(MetricsManager::new("test").unwrap());

            let sink =
                PrometheusSink::new_with_component_health_state(manager.clone(), "test", true)
                    .unwrap();

            sink.try_handle_event(&context, &report).unwrap();

            let scrape = manager.export_metrics().unwrap();

            let samples: Vec<_> = scrape
                .lines()
                .filter(|line| line.starts_with("test_component_health_"))
                .collect();

            assert_eq!(context.switch_serial(), Some(legacy_identity), "{switch}");
            assert_eq!(endpoint.log_identity(), legacy_identity, "{switch}");

            assert_eq!(
                samples.len(),
                2 * usize::from(expected_uid.is_some()),
                "{switch}: {samples:?}"
            );

            if let Some(uid) = expected_uid {
                let label = format!("component_uid=\"{uid}\"");

                assert!(
                    samples.iter().all(|sample| sample.contains(&label)),
                    "{switch}: {samples:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_static_switch_endpoint_omits_invalid_or_nil_domain_uuid() {
        let nil_domain_uuid = NvLinkFabricId::nil().to_string();

        let cases = [
            ("10.0.1.2", "11:22:33:44:55:67", "not-a-uuid"),
            ("10.0.1.3", "11:22:33:44:55:68", nil_domain_uuid.as_str()),
        ];

        let configs = cases
            .iter()
            .copied()
            .map(|(ip_address, mac_address, domain_uuid)| StaticBmcEndpoint {
                ip: ip(ip_address),
                port: Some(443),
                mac: mac_address.to_string(),
                credentials_profile: None,
                machine: None,
                power_shelf: None,
                switch: Some(StaticSwitchEndpoint {
                    id: None,
                    serial: Some(mac_address.to_string()),
                    slot_number: None,
                    tray_index: None,
                    nvlink_domain_uuid: Some(domain_uuid.to_string()),
                    endpoint_role: StaticSwitchEndpointRole::Host,
                    is_primary: false,
                    nmxc_enabled: None,
                    nmxt_enabled: None,
                }),
                rack_id: None,
                labels: Default::default(),
                periodic_logs: false,
            })
            .collect::<Vec<_>>();

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), cases.len());

        assert!(endpoints.iter().all(|endpoint| {
            endpoint
                .switch_data()
                .is_some_and(|switch| switch.nvlink_domain_uuid.is_none())
        }));
    }

    #[tokio::test]
    async fn test_static_endpoint_with_power_shelf_metadata() {
        let power_shelf_id = test_power_shelf_id("power-shelf-a");
        let domain_uuid = NvLinkFabricId::new();
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.2.1"),
            port: Some(443),
            mac: "22:33:44:55:66:77".to_string(),
            credentials_profile: None,
            machine: None,
            power_shelf: Some(StaticPowerShelfEndpoint {
                id: Some(power_shelf_id.to_string()),
                serial: Some("PS-001".to_string()),
                nvlink_domain_uuid: Some(domain_uuid.to_string()),
            }),
            switch: None,
            rack_id: None,
            labels: Default::default(),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        match &endpoints[0].metadata {
            Some(EndpointMetadata::PowerShelf(power_shelf)) => {
                assert_eq!(power_shelf.id, Some(power_shelf_id));
                assert_eq!(power_shelf.serial.as_deref(), Some("PS-001"));
                assert_eq!(power_shelf.nvlink_domain_uuid, Some(domain_uuid));
            }
            other => panic!("expected PowerShelf metadata, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_static_endpoint_without_power_shelf_serial_preserves_absence() {
        let power_shelf_id = test_power_shelf_id("power-shelf-without-serial");
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.2.2"),
            port: Some(443),
            mac: "22:33:44:55:66:88".to_string(),
            credentials_profile: None,
            machine: None,
            power_shelf: Some(StaticPowerShelfEndpoint {
                id: Some(power_shelf_id.to_string()),
                serial: None,
                nvlink_domain_uuid: Some(NvLinkFabricId::nil().to_string()),
            }),
            switch: None,
            rack_id: None,
            labels: Default::default(),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        match &endpoints[0].metadata {
            Some(EndpointMetadata::PowerShelf(power_shelf)) => {
                assert_eq!(power_shelf.id, Some(power_shelf_id));
                assert_eq!(power_shelf.serial, None);
                assert_eq!(power_shelf.nvlink_domain_uuid, None);
            }
            other => panic!("expected PowerShelf metadata, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_static_machine_endpoint_sets_placement_and_nvlink_metadata() {
        let machine_id = "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0"
            .parse()
            .expect("valid machine id");
        let domain_uuid = "00000000-0000-0000-0000-000000000000"
            .parse()
            .expect("valid NVLink domain UUID");
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.1.2"),
            port: Some(443),
            mac: "11:22:33:44:55:11".to_string(),
            credentials_profile: None,
            machine: Some(StaticMachineEndpoint {
                id: Some("fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0".to_string()),
                serial: Some("MN-001".to_string()),
                slot_number: Some(15),
                tray_index: Some(5),
                nvlink_domain_uuid: Some("00000000-0000-0000-0000-000000000000".to_string()),
                driver_version: Some(" 570.82 ".to_string()),
            }),
            power_shelf: None,
            switch: None,
            rack_id: Some("RACK_1".to_string()),
            labels: std::collections::BTreeMap::from([("site".to_string(), "dev".to_string())]),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        assert_eq!(
            endpoints[0]
                .rack_id
                .as_ref()
                .map(|rack_id| rack_id.as_str()),
            Some("RACK_1")
        );
        assert_eq!(
            endpoints[0].labels.get("site").map(String::as_str),
            Some("dev")
        );
        match &endpoints[0].metadata {
            Some(EndpointMetadata::Machine(machine)) => {
                assert_eq!(machine.machine_id, Some(machine_id));
                assert_eq!(machine.machine_serial.as_deref(), Some("MN-001"));
                assert_eq!(machine.slot_number, Some(15));
                assert_eq!(machine.tray_index, Some(5));
                assert_eq!(machine.nvlink_domain_uuid, Some(domain_uuid));
                assert_eq!(machine.driver_version.as_deref(), Some("570.82"));
            }
            other => panic!("expected Machine metadata, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_static_machine_endpoint_omits_empty_driver_version() {
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.1.3"),
            port: Some(443),
            mac: "11:22:33:44:55:12".to_string(),
            credentials_profile: None,
            machine: Some(StaticMachineEndpoint {
                id: Some("fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0".to_string()),
                serial: None,
                slot_number: None,
                tray_index: None,
                nvlink_domain_uuid: None,
                driver_version: Some("  ".to_string()),
            }),
            power_shelf: None,
            switch: None,
            rack_id: None,
            labels: Default::default(),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        match &endpoints[0].metadata {
            Some(EndpointMetadata::Machine(machine)) => {
                assert_eq!(machine.driver_version, None);
            }
            other => panic!("expected Machine metadata, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_static_endpoint_without_switch_serial_has_no_metadata() {
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.0.1"),
            port: Some(443),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            credentials_profile: None,
            machine: None,
            power_shelf: None,
            switch: None,
            rack_id: None,
            labels: Default::default(),
            periodic_logs: false,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        assert!(endpoints[0].metadata.is_none());
        assert!(!endpoints[0].supports_periodic_logs());
    }

    #[tokio::test]
    async fn test_static_endpoint_without_metadata_opts_in_to_periodic_logs() {
        let configs = vec![StaticBmcEndpoint {
            ip: ip("10.0.0.1"),
            port: Some(443),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            credentials_profile: None,
            machine: None,
            power_shelf: None,
            switch: None,
            rack_id: None,
            labels: Default::default(),
            periodic_logs: true,
        }];

        let source = StaticEndpointSource::from_config(
            &configs,
            &reqwest(),
            None,
            10,
            crate::bmc::BmcInstrumentation::new(carbide_instrument::Instrumentation::noop(), None),
            test_credentials(),
        );
        let endpoints = source.fetch_bmc_hosts().await.unwrap();

        assert_eq!(endpoints.len(), 1);
        assert!(endpoints[0].metadata.is_none());
        assert!(endpoints[0].periodic_logs);
        assert!(endpoints[0].supports_periodic_logs());
    }

    struct FailingSource;

    impl EndpointSource for FailingSource {
        fn fetch_bmc_hosts<'a>(
            &'a self,
        ) -> BoxFuture<'a, Result<Vec<Arc<BmcEndpoint>>, HealthError>> {
            Box::pin(async {
                Err(HealthError::GenericError(
                    "simulated endpoint source failure".to_string(),
                ))
            })
        }
    }

    struct AuthoritativeSource {
        endpoints: Vec<Arc<BmcEndpoint>>,
        components: Vec<ComponentInventory>,
        inventory_fails: bool,
    }

    impl EndpointSource for AuthoritativeSource {
        fn fetch_bmc_hosts<'a>(
            &'a self,
        ) -> BoxFuture<'a, Result<Vec<Arc<BmcEndpoint>>, HealthError>> {
            Box::pin(async move { Ok(self.endpoints.clone()) })
        }

        fn fetch_snapshot<'a>(&'a self) -> BoxFuture<'a, Result<EndpointSnapshot, HealthError>> {
            Box::pin(async move {
                let inventory = if self.inventory_fails {
                    Err(HealthError::GenericError(
                        "simulated inventory failure".to_string(),
                    ))
                } else {
                    Ok(Some(InventorySnapshot {
                        racks: Vec::new(),
                        components: self.components.clone(),
                    }))
                };
                Ok(EndpointSnapshot {
                    endpoints: self.endpoints.clone(),
                    inventory,
                })
            })
        }
    }

    #[tokio::test]
    async fn test_composite_endpoint_source_propagates_errors() {
        let endpoints = vec![super::super::test_support::test_endpoint(
            MacAddress::from_str("00:11:22:33:44:55").unwrap(),
        )];
        let source_ok = Arc::new(StaticEndpointSource::new(endpoints));
        let source_fail = Arc::new(FailingSource);
        let composite = CompositeEndpointSource::new(vec![source_ok, source_fail]);

        let result = composite.fetch_bmc_hosts().await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn composite_inventory_excludes_auxiliary_endpoints() {
        let authoritative_endpoint = Arc::new(super::super::test_support::test_endpoint(
            MacAddress::from_str("00:11:22:33:44:55").unwrap(),
        ));
        let auxiliary_endpoint = Arc::new(super::super::test_support::test_endpoint(
            MacAddress::from_str("00:11:22:33:44:66").unwrap(),
        ));
        let component = ComponentInventory {
            rack_id: RackId::new("RACK_1"),
            metadata: EndpointMetadata::PowerShelf(PowerShelfData {
                id: Some(test_power_shelf_id("power-shelf-a")),
                serial: None,
                nvlink_domain_uuid: None,
            }),
            bmc_mac: Some(MacAddress::from_str("00:11:22:33:44:55").unwrap()),
        };
        let authoritative = Arc::new(AuthoritativeSource {
            endpoints: vec![authoritative_endpoint.clone()],
            components: vec![component.clone()],
            inventory_fails: false,
        });
        let auxiliary = Arc::new(StaticEndpointSource::new(vec![
            auxiliary_endpoint.as_ref().clone(),
        ]));
        let composite = CompositeEndpointSource::new(vec![authoritative, auxiliary]);

        let snapshot = composite.fetch_snapshot().await.unwrap();
        let inventory = snapshot.inventory.unwrap().unwrap();

        assert_eq!(snapshot.endpoints.len(), 2);
        assert_eq!(inventory.components, vec![component]);
    }

    #[tokio::test]
    async fn composite_preserves_endpoints_when_inventory_is_incomplete() {
        let endpoint = Arc::new(super::super::test_support::test_endpoint(
            MacAddress::from_str("00:11:22:33:44:55").unwrap(),
        ));
        let authoritative = Arc::new(AuthoritativeSource {
            endpoints: vec![endpoint],
            components: Vec::new(),
            inventory_fails: true,
        });
        let composite = CompositeEndpointSource::new(vec![authoritative]);

        let snapshot = composite.fetch_snapshot().await.unwrap();

        assert_eq!(snapshot.endpoints.len(), 1);
        assert!(snapshot.inventory.is_err());
    }
}
