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

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::{StreamExt, stream};
use nv_redfish::ServiceRoot;
use nv_redfish::core::{Bmc, EntityTypeRef, ToSnakeCase};

use crate::HealthError;
use crate::collectors::inventory::{
    DiscoveredEntity, EntityInventory, GpuIdentity, SharedInventory, ShelfPower, normalize_odata_id,
};
use crate::collectors::runtime::{IterationResult, PeriodicCollector};
use crate::endpoint::BmcEndpoint;
use crate::sink::{CollectorEvent, DataSink, EventContext, ResourceStatusObservation};

/// Configuration for the entity discovery collector
pub struct EntityDiscoveryCollectorConfig<B: Bmc> {
    pub(crate) shared: SharedInventory<B>,

    /// Destination for resource observations when status projection is enabled.
    pub resource_status_sink: Option<Arc<dyn DataSink>>,

    /// Bounds local fan-out to the endpoint Redfish operation limit.
    pub request_concurrency: NonZeroUsize,

    /// Collect chassis and power-subsystem status. Enabled for power-shelf
    /// endpoints only.
    pub collect_shelf_power: bool,
    /// Label GPU telemetry with the identity of the device that produced it.
    ///
    /// Read from resources discovery already fetches, so this adds no Redfish
    /// requests; it is opt-in only because it adds metric labels.
    pub gpu_identity: bool,
}

pub struct EntityDiscoveryCollector<B: Bmc> {
    endpoint: Arc<BmcEndpoint>,
    bmc: Arc<B>,
    shared: SharedInventory<B>,
    request_concurrency: usize,
    collect_shelf_power: bool,
    gpu_identity: bool,
    resource_status_sink: Option<Arc<dyn DataSink>>,
    event_context: EventContext,
    generation: u64,
}

impl<B: Bmc + 'static> PeriodicCollector<B> for EntityDiscoveryCollector<B> {
    type Config = EntityDiscoveryCollectorConfig<B>;

    fn new_runner(
        bmc: Arc<B>,
        endpoint: Arc<BmcEndpoint>,
        config: Self::Config,
    ) -> Result<Self, HealthError> {
        let event_context =
            EventContext::from_endpoint(endpoint.as_ref(), "entity_discovery_collector");
        Ok(Self {
            endpoint,
            bmc,
            shared: config.shared,
            request_concurrency: config.request_concurrency.get(),
            collect_shelf_power: config.collect_shelf_power,
            gpu_identity: config.gpu_identity,
            resource_status_sink: config.resource_status_sink,
            event_context,
            generation: 0,
        })
    }

    async fn run_iteration(&mut self) -> Result<IterationResult, HealthError> {
        let fetch_failures = AtomicUsize::new(0);
        let entities = self.discover_entities(&fetch_failures).await?;
        let entity_count = entities.len();

        self.generation = self.generation.wrapping_add(1);
        self.shared.store(Some(Arc::new(EntityInventory {
            entities,
            discovered_at: std::time::Instant::now(),
            generation: self.generation,
        })));

        tracing::info!(
            bmc = %self.endpoint.key(),
            rack_id = self.endpoint.rack_id.as_ref().map(tracing::field::display),
            entity_count,
            generation = self.generation,
            "Published entity inventory snapshot"
        );

        Ok(IterationResult {
            refresh_triggered: true,
            entity_count: Some(entity_count),
            fetch_failures: fetch_failures.load(Ordering::Relaxed),
        })
    }

    fn collector_type(&self) -> &'static str {
        "entity_discovery_collector"
    }

    async fn stop(&mut self) {
        // Clear the snapshot so readers stop emitting for a removed endpoint.
        self.shared.store(None);
    }
}

impl<B: Bmc + 'static> EntityDiscoveryCollector<B> {
    fn emit_resource_status(&self, observation: ResourceStatusObservation) {
        if let Some(sink) = &self.resource_status_sink {
            sink.handle_event(
                &self.event_context,
                &CollectorEvent::ResourceStatusObservation(Box::new(observation)),
            );
        }
    }

    fn record_failure<T, E: std::fmt::Debug>(
        &self,
        result: Result<T, E>,
        context: &str,
        fetch_failures: &AtomicUsize,
    ) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                fetch_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    ?error,
                    context,
                    bmc_address = ?self.endpoint.addr,
                    rack_id = self.endpoint.rack_id.as_ref().map(tracing::field::display),
                    "Discovery fetch failed"
                );
                None
            }
        }
    }

    async fn discover_entities(
        &self,
        fetch_failures: &AtomicUsize,
    ) -> Result<Vec<DiscoveredEntity<B>>, HealthError> {
        let service_root = ServiceRoot::new(self.bmc.clone()).await?;

        let mut entities = Vec::new();
        let mut sensor_ids = HashSet::new();

        // A power shelf has no ComputerSystems, and Delta shelves do not serve
        // `/redfish/v1/Systems` at all. nv-redfish files a vendor-less Redfish
        // 1.9.0 service root under its anonymous quirk bucket and guesses that
        // URL when the root omits it, so asking would turn the 404 into a fatal
        // iteration and hide every supply of the shelf.
        let systems = if self.collect_shelf_power {
            None
        } else {
            service_root.systems().await?
        };
        let mut system_statuses = Vec::new();
        if let Some(systems) = systems {
            for system in systems.members().await? {
                let system = Arc::new(system);
                let raw = system.raw();
                system_statuses.push(raw);

                self.discover_processors(&system, fetch_failures, &mut entities, &mut sensor_ids)
                    .await;
                self.discover_memory(&system, fetch_failures, &mut entities, &mut sensor_ids)
                    .await;
                self.discover_drives(&system, fetch_failures, &mut entities, &mut sensor_ids)
                    .await;
            }
        }
        if !system_statuses.is_empty() {
            self.emit_resource_status(ResourceStatusObservation::System(system_statuses));
        }

        // Which processors are GPUs is the authoritative evidence that a chassis
        // holds a GPU, and processors are all discovered by now. Collected once
        // rather than per chassis, since every chassis consults the same set.
        let gpu_processors = if self.gpu_identity {
            gpu_processor_ids(&entities)
        } else {
            HashSet::new()
        };

        let mut chassis_statuses = Vec::new();
        if let Some(chassis_list) = service_root.chassis().await? {
            for chassis in chassis_list.members().await? {
                let chassis = Arc::new(chassis);
                let raw = chassis.raw();
                chassis_statuses.push(raw);

                self.discover_power_supplies(
                    &chassis,
                    fetch_failures,
                    &mut entities,
                    &mut sensor_ids,
                )
                .await;
                self.discover_chassis(
                    &chassis,
                    &gpu_processors,
                    fetch_failures,
                    &mut entities,
                    &mut sensor_ids,
                )
                .await;
            }
        }
        if !chassis_statuses.is_empty() {
            self.emit_resource_status(ResourceStatusObservation::Chassis(chassis_statuses));
        }

        Ok(entities)
    }

    async fn discover_processors(
        &self,
        system: &Arc<nv_redfish::computer_system::ComputerSystem<B>>,
        fetch_failures: &AtomicUsize,
        entities: &mut Vec<DiscoveredEntity<B>>,
        sensor_ids: &mut HashSet<String>,
    ) {
        let processors = self
            .record_failure(system.processors().await, "get processors", fetch_failures)
            .flatten()
            .unwrap_or_default();

        let discovered: Vec<_> = stream::iter(processors)
            .map(|processor| async move {
                let processor = Arc::new(processor);
                let env = processor.environment_sensor_links().await;
                let metric = processor.metrics_sensor_links().await;
                (processor, env, metric)
            })
            .buffer_unordered(self.request_concurrency)
            .collect()
            .await;

        for (entity, env, metric) in discovered {
            let env = self
                .record_failure(env, "get processor environment sensors", fetch_failures)
                .unwrap_or_default();
            let metric = self
                .record_failure(metric, "get processor metric sensors", fetch_failures)
                .unwrap_or_default();
            let sensors: Vec<_> = env.into_iter().chain(metric).collect();
            for sensor in &sensors {
                sensor_ids.insert(sensor.odata_id().to_string());
            }
            let gpu = if self.gpu_identity {
                gpu_identity_from_processor(&entity)
            } else {
                None
            };
            entities.push(DiscoveredEntity::Processor {
                entity,
                system: system.clone(),
                sensors,
                gpu,
            });
        }
    }

    async fn discover_memory(
        &self,
        system: &Arc<nv_redfish::computer_system::ComputerSystem<B>>,
        fetch_failures: &AtomicUsize,
        entities: &mut Vec<DiscoveredEntity<B>>,
        sensor_ids: &mut HashSet<String>,
    ) {
        let memory_modules = self
            .record_failure(
                system.memory_modules().await,
                "get memory modules",
                fetch_failures,
            )
            .flatten()
            .unwrap_or_default();

        let discovered: Vec<_> = stream::iter(memory_modules)
            .map(|memory| async move {
                let memory = Arc::new(memory);
                let sensors = memory.environment_sensor_links().await;
                (memory, sensors)
            })
            .buffer_unordered(self.request_concurrency)
            .collect()
            .await;

        for (entity, sensors) in discovered {
            let sensors = self
                .record_failure(sensors, "get memory environment sensors", fetch_failures)
                .unwrap_or_default();
            for sensor in &sensors {
                sensor_ids.insert(sensor.odata_id().to_string());
            }
            entities.push(DiscoveredEntity::Memory {
                entity,
                system: system.clone(),
                sensors,
            });
        }
    }

    async fn discover_drives(
        &self,
        system: &Arc<nv_redfish::computer_system::ComputerSystem<B>>,
        fetch_failures: &AtomicUsize,
        entities: &mut Vec<DiscoveredEntity<B>>,
        sensor_ids: &mut HashSet<String>,
    ) {
        let storage_list = self
            .record_failure(
                system.storage_controllers().await,
                "get storage",
                fetch_failures,
            )
            .flatten()
            .unwrap_or_default();

        for storage in storage_list {
            let storage = Arc::new(storage);
            let drives = self
                .record_failure(storage.drives().await, "get drives", fetch_failures)
                .flatten()
                .unwrap_or_default();

            let discovered: Vec<_> = stream::iter(drives)
                .map(|drive| async move {
                    let drive = Arc::new(drive);
                    let sensors = drive.environment_sensor_links().await;
                    (drive, sensors)
                })
                .buffer_unordered(self.request_concurrency)
                .collect()
                .await;

            for (entity, sensors) in discovered {
                let sensors = self
                    .record_failure(sensors, "get drive environment sensors", fetch_failures)
                    .unwrap_or_default();
                for sensor in &sensors {
                    sensor_ids.insert(sensor.odata_id().to_string());
                }
                entities.push(DiscoveredEntity::Drive {
                    entity,
                    storage: storage.clone(),
                    system: system.clone(),
                    sensors,
                });
            }
        }
    }

    async fn discover_power_supplies(
        &self,
        chassis: &Arc<nv_redfish::chassis::Chassis<B>>,
        fetch_failures: &AtomicUsize,
        entities: &mut Vec<DiscoveredEntity<B>>,
        sensor_ids: &mut HashSet<String>,
    ) {
        // LiteOn reports capacity only as the non-standard string
        // `CapacityWatts`, which the generic `PowerSupply` schema drops, so the
        // OEM schema is fetched alongside. nv-redfish returns `Ok(None)` for any
        // other manufacturer without a request. On a LiteOn chassis this
        // re-fetches `PowerSubsystem`, the collection, and each supply; the
        // accessor takes no pre-fetched resources, so the duplicate is accepted
        // at discovery cadence rather than worked around here.
        let liteon_links = self
            .record_failure(
                chassis.oem_liteon_power_supply_links().await,
                "get LiteOn OEM power supply links",
                fetch_failures,
            )
            .flatten()
            .unwrap_or_default();
        let fetched_liteon: Vec<_> = stream::iter(liteon_links)
            .map(|link| async move {
                let id = normalize_odata_id(&link.odata_id().to_string()).to_string();
                (id, link.fetch().await)
            })
            .buffer_unordered(self.request_concurrency)
            .collect()
            .await;
        let liteon_by_id: HashMap<_, _> = fetched_liteon
            .into_iter()
            .filter_map(|(id, result)| {
                self.record_failure(result, "get LiteOn OEM power supply", fetch_failures)
                    .map(|supply| (id, supply))
            })
            .collect();

        let power_supplies = self
            .record_failure(
                chassis.power_supplies().await,
                "get power supplies",
                fetch_failures,
            )
            .unwrap_or_default();

        let discovered: Vec<_> = stream::iter(power_supplies)
            .map(|ps| async move {
                let ps = Arc::new(ps);
                let sensors = ps.metrics_sensor_links().await;
                (ps, sensors)
            })
            .buffer_unordered(self.request_concurrency)
            .collect()
            .await;

        for (entity, sensors) in discovered {
            let sensors = self
                .record_failure(sensors, "get power supply metric sensors", fetch_failures)
                .unwrap_or_default();
            for sensor in &sensors {
                sensor_ids.insert(sensor.odata_id().to_string());
            }
            let entity_id = entity.raw().odata_id.to_string();
            let (oem_power_output, oem_fan_speed_target_percent) = match entity.oem_delta() {
                Ok(Some(delta)) => (delta.power(), delta.fan_speed_target()),
                Ok(None) => (None, None),
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        power_supply = %entity.raw().odata_id,
                        bmc_address = ?self.endpoint.addr,
                        rack_id = self.endpoint.rack_id.as_ref().map(tracing::field::display),
                        "Ignoring unparsable Delta OEM power supply data"
                    );
                    (None, None)
                }
            };
            let oem_capacity_watts = if entity.raw().power_capacity_watts.flatten().is_some() {
                None
            } else {
                liteon_by_id
                    .get(normalize_odata_id(&entity_id))
                    .and_then(|supply| {
                        supply
                            .capacity_watts
                            .as_ref()
                            .and_then(Option::as_deref)
                    })
                    .and_then(|raw| {
                        let parsed = parse_oem_capacity_watts(raw);
                        if parsed.is_none() {
                            // A fixed firmware value, repeated every cycle;
                            // the metric is simply absent, so this is not a
                            // warning.
                            tracing::debug!(
                                capacity_watts = raw,
                                power_supply = %entity.raw().odata_id,
                                bmc_address = ?self.endpoint.addr,
                                rack_id = self.endpoint.rack_id.as_ref().map(tracing::field::display),
                                "Ignoring invalid LiteOn OEM power supply capacity"
                            );
                        }
                        parsed
                    })
            };
            entities.push(DiscoveredEntity::PowerSupply {
                entity,
                chassis: chassis.clone(),
                sensors,
                oem_capacity_watts,
                oem_power_output,
                oem_fan_speed_target_percent,
            });
        }
    }

    async fn discover_chassis(
        &self,
        chassis: &Arc<nv_redfish::chassis::Chassis<B>>,
        gpu_processors: &HashSet<String>,
        fetch_failures: &AtomicUsize,
        entities: &mut Vec<DiscoveredEntity<B>>,
        sensor_ids: &mut HashSet<String>,
    ) {
        let sensors = match chassis.sensor_links().await {
            Ok(Some(sensors)) => sensors,
            Ok(None) => Vec::new(),
            Err(error) => {
                fetch_failures.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    ?error,
                    bmc_address = ?self.endpoint.addr,
                    rack_id = self.endpoint.rack_id.as_ref().map(tracing::field::display),
                    "Failed to get chassis sensors"
                );
                Vec::new()
            }
        };

        let sensors: Vec<_> = sensors
            .into_iter()
            .filter(|sensor| sensor_ids.insert(sensor.odata_id().to_string()))
            .collect();

        let shelf_power = if self.collect_shelf_power {
            Some(self.discover_shelf_power(chassis, fetch_failures).await)
        } else {
            None
        };

        let gpu = if self.gpu_identity {
            gpu_identity_from_chassis(chassis, gpu_processors)
        } else {
            None
        };

        // A sensorless chassis is normally not worth tracking, but one holding a
        // GPU is still needed to attribute SSE log records, and a power-shelf
        // chassis carries the shelf power evidence.
        if sensors.is_empty() && gpu.is_none() && shelf_power.is_none() {
            return;
        }

        entities.push(DiscoveredEntity::Chassis {
            entity: chassis.clone(),
            sensors,
            shelf_power,
            gpu,
        });
    }

    async fn discover_shelf_power(
        &self,
        chassis: &nv_redfish::chassis::Chassis<B>,
        fetch_failures: &AtomicUsize,
    ) -> ShelfPower {
        let Some(power_subsystem_ref) = &chassis.raw().power_subsystem else {
            return ShelfPower { subsystem: None };
        };
        let subsystem = self.record_failure(
            power_subsystem_ref.get(self.bmc.as_ref()).await,
            "get power subsystem",
            fetch_failures,
        );
        ShelfPower { subsystem }
    }
}

/// Parses the LiteOn `CapacityWatts` string into watts.
///
/// Accepts a finite, positive number with surrounding whitespace. Zero is
/// treated as a placeholder rather than a capacity, so the metric is omitted
/// instead of publishing a present supply with no capacity.
fn parse_oem_capacity_watts(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

/// Whether a processor is a GPU, per the Redfish `ProcessorType` enumeration.
///
/// Schema-defined rather than inferred from the id, which matters because ids
/// containing `GPU` are not exclusive to GPUs: HGX baseboards expose an
/// `HGX_ERoT_GPU_SXM_1` root-of-trust device per GPU, carrying its own
/// unrelated UUID.
pub(in crate::collectors) fn is_gpu_processor<B: Bmc>(
    processor: &nv_redfish::computer_system::Processor<B>,
) -> bool {
    processor
        .raw()
        .processor_type
        .flatten()
        .is_some_and(|processor_type| processor_type.to_snake_case() == "gpu")
}

/// Read a GPU processor's identity from its own Redfish resource.
///
/// Yields nothing for non-GPU processors, which is the common case: a host CPU
/// must not be labelled with `gpu_*` attributes.
pub(in crate::collectors) fn gpu_identity_from_processor<B: Bmc>(
    processor: &nv_redfish::computer_system::Processor<B>,
) -> Option<GpuIdentity> {
    if !is_gpu_processor(processor) {
        return None;
    }

    let raw = processor.raw();

    let identity = GpuIdentity {
        uuid: raw
            .uuid
            .as_ref()
            .and_then(Option::as_ref)
            .and_then(|guid| guid.as_uuid())
            .map(ToString::to_string),
        serial: raw.serial_number.clone().flatten(),
        model: raw.model.clone().flatten(),
        // A processor does not report its enclosure's serial, and resolving the
        // link would cost a fetch. On SXM hardware the GPU chassis reports the
        // same serial as the GPU itself, so nothing is lost that `gpu_serial`
        // does not already carry.
        chassis_serial: None,
    };

    (!identity.is_empty()).then_some(identity)
}

/// Redfish ids of the GPUs among the discovered processors.
///
/// Keyed by `@odata.id` so a chassis can be matched against its
/// `Links/Processors` entries without refetching them.
pub(in crate::collectors) fn gpu_processor_ids<B: Bmc>(
    entities: &[DiscoveredEntity<B>],
) -> HashSet<String> {
    entities
        .iter()
        .filter_map(|entity| match entity {
            DiscoveredEntity::Processor { entity, .. } if is_gpu_processor(entity) => {
                Some(entity.raw().odata_id.to_string())
            }
            _ => None,
        })
        .collect()
}

/// Whether a chassis holds a GPU.
///
/// Selection must be affirmative: a chassis reports a UUID whether or not it
/// holds a GPU, so labelling by elimination would attribute `gpu_*` attributes
/// to NVSwitch modules and root-of-trust components, corrupting the per-device
/// history these attributes exist to preserve.
///
/// A `Links/Processors` entry naming a discovered GPU is the authoritative
/// signal; [`id_names_gpu_module`] covers platforms that omit it.
fn is_gpu_chassis<B: Bmc>(
    chassis: &nv_redfish::chassis::Chassis<B>,
    gpu_processors: &HashSet<String>,
) -> bool {
    let raw = chassis.raw();

    let links_a_gpu_processor = raw
        .links
        .as_ref()
        .and_then(|links| links.processors.as_ref())
        .is_some_and(|processors| {
            processors
                .iter()
                .any(|processor| gpu_processors.contains(&processor.odata_id().to_string()))
        });

    links_a_gpu_processor || id_names_gpu_module(&raw.id)
}

/// Whether a chassis id names a GPU module, for platforms that expose GPU
/// modules without a corresponding GPU `Processor` to link to.
///
/// This is the same `HGX_GPU_` convention the SKU GPU-count check already
/// relies on. A substring test would be wrong here: an HGX baseboard exposes an
/// `HGX_ERoT_GPU_SXM_1` root-of-trust component per GPU, which reports its own
/// unrelated UUID and would otherwise be labelled as the GPU itself.
fn id_names_gpu_module(id: &str) -> bool {
    id.starts_with("HGX_GPU_") && !id.contains("NVSwitch")
}

/// Read the identity of the GPU a chassis holds, from the chassis' own resource.
///
/// A GPU module chassis reports the GPU's UUID, serial and model directly, so
/// no traversal to the processor or PCIe device is needed.
pub(in crate::collectors) fn gpu_identity_from_chassis<B: Bmc>(
    chassis: &nv_redfish::chassis::Chassis<B>,
    gpu_processors: &HashSet<String>,
) -> Option<GpuIdentity> {
    if !is_gpu_chassis(chassis, gpu_processors) {
        return None;
    }

    let raw = chassis.raw();
    let serial = raw.serial_number.clone().flatten();

    let identity = GpuIdentity {
        uuid: raw
            .uuid
            .as_ref()
            .and_then(Option::as_ref)
            .and_then(|guid| guid.as_uuid())
            .map(ToString::to_string),
        serial: serial.clone(),
        model: raw.model.clone().flatten(),
        // On SXM baseboards the enclosing chassis *is* the GPU module, so its
        // serial is the module serial rather than a host chassis serial.
        chassis_serial: serial,
    };

    (!identity.is_empty()).then_some(identity)
}

#[cfg(test)]
mod oem_capacity_tests {
    use carbide_test_support::{Check, check_values};

    use super::parse_oem_capacity_watts;

    #[test]
    fn parse_oem_capacity_watts_cases() {
        check_values(
            [
                Check {
                    scenario: "integer string",
                    input: "5500",
                    expect: Some(5500.0),
                },
                Check {
                    scenario: "surrounding whitespace is trimmed",
                    input: " 5500 ",
                    expect: Some(5500.0),
                },
                Check {
                    scenario: "fractional string",
                    input: "5500.5",
                    expect: Some(5500.5),
                },
                Check {
                    scenario: "unit suffix is not a number",
                    input: "5500W",
                    expect: None,
                },
                Check {
                    scenario: "empty string",
                    input: "",
                    expect: None,
                },
                Check {
                    scenario: "zero is a placeholder",
                    input: "0",
                    expect: None,
                },
                Check {
                    scenario: "negative",
                    input: "-1",
                    expect: None,
                },
                Check {
                    scenario: "not finite",
                    input: "inf",
                    expect: None,
                },
            ],
            parse_oem_capacity_watts,
        );
    }
}

#[cfg(test)]
mod gpu_chassis_naming_tests {
    use super::id_names_gpu_module;

    #[test]
    fn gpu_module_chassis_ids_are_recognised() {
        for id in ["HGX_GPU_SXM_1", "HGX_GPU_SXM_8", "HGX_GPU_0"] {
            assert!(id_names_gpu_module(id), "{id} names a GPU module");
        }
    }

    /// The per-GPU root-of-trust component sits beside the GPU and reports its
    /// own UUID, so claiming it as the GPU would attribute one device's identity
    /// to another. Its id contains the GPU's name, which is why the test is
    /// anchored at the start rather than a substring match.
    #[test]
    fn erot_and_nvswitch_chassis_ids_are_rejected() {
        for id in [
            "HGX_ERoT_GPU_SXM_1",
            "HGX_NVSwitch_0",
            "HGX_GPU_NVSwitch_0",
            "HGX_Chassis_0",
            "CPUBaseboard",
            "",
        ] {
            assert!(!id_names_gpu_module(id), "{id} does not name a GPU module");
        }
    }
}

#[cfg(test)]
mod bmc_mock_integration_tests {
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arc_swap::ArcSwapOption;
    use bmc_mock::injection::{Action, Rule, RuleId, Selector};
    use bmc_mock::test_support::{
        TestBmc, TestBmcHandle, liteon_powershelf_bmc, nvidia_dgx_h100_bmc, wiwynn_gb200_bmc,
    };
    use serde_json::json;

    use super::{
        EntityDiscoveryCollector, gpu_identity_from_chassis, gpu_identity_from_processor,
        is_gpu_processor,
    };
    use crate::collectors::inventory::{DiscoveredEntity, GpuIdentity};
    use crate::endpoint::test_support::{mac, test_endpoint};
    use crate::sink::EventContext;

    fn test_event_context() -> EventContext {
        EventContext::from_endpoint(
            &test_endpoint(mac("00:00:00:00:00:01")),
            "entity_discovery_collector",
        )
    }

    /// Runs power supply discovery on the LiteOn shelf fixture and returns the
    /// OEM capacity resolved for each supply, keyed by supply id.
    async fn liteon_oem_capacities(h: &TestBmcHandle) -> (BTreeMap<String, Option<f64>>, usize) {
        let chassis = h
            .service_root
            .chassis()
            .await
            .expect("chassis collection")
            .expect("chassis collection is present")
            .members()
            .await
            .expect("chassis members")
            .into_iter()
            .next()
            .expect("fixture has one chassis");
        let collector = EntityDiscoveryCollector::<TestBmc> {
            endpoint: Arc::new(test_endpoint(mac("00:11:22:33:44:55"))),
            bmc: h.bmc.clone(),
            shared: Arc::new(ArcSwapOption::empty()),
            request_concurrency: 2,
            collect_shelf_power: true,
            gpu_identity: false,
            resource_status_sink: None,
            event_context: test_event_context(),
            generation: 0,
        };
        let fetch_failures = AtomicUsize::new(0);
        let mut entities = Vec::new();
        let mut sensor_ids = HashSet::new();
        collector
            .discover_power_supplies(
                &Arc::new(chassis),
                &fetch_failures,
                &mut entities,
                &mut sensor_ids,
            )
            .await;

        let capacities = entities
            .iter()
            .filter_map(|entity| match entity {
                DiscoveredEntity::PowerSupply {
                    entity,
                    oem_capacity_watts,
                    ..
                } => Some((entity.raw().id.clone(), *oem_capacity_watts)),
                _ => None,
            })
            .collect();
        (capacities, fetch_failures.load(Ordering::Relaxed))
    }

    /// The LiteOn fixture carries `CapacityWatts` as a string on every supply and
    /// no standard `PowerCapacityWatts`, so this is the only test that proves the
    /// OEM fetch, the id pairing, and the parse work together. Supply 5 is
    /// patched to a non-numeric value to prove a bad value drops only its own
    /// capacity and counts as no fetch failure.
    #[tokio::test]
    async fn liteon_supplies_resolve_capacity_from_oem_schema() {
        let h = liteon_powershelf_bmc().await;
        h.state.injection.upsert(Rule {
            id: RuleId::from("liteon-bad-capacity"),
            selector: Selector::OdataId(
                "/redfish/v1/Chassis/powershelf/PowerSubsystem/PowerSupplies/5".to_string(),
            ),
            action: Action::JsonMerge(json!({ "CapacityWatts": "n/a" })),
            remaining: None,
        });

        let (capacities, fetch_failures) = liteon_oem_capacities(&h).await;

        let expected: BTreeMap<String, Option<f64>> = (0..=5)
            .map(|idx| (idx.to_string(), (idx != 5).then_some(5500.0)))
            .collect();
        assert_eq!(capacities, expected);
        assert_eq!(fetch_failures, 0);
    }

    /// Delta reports capacity as the *standard* `PowerCapacityWatts`, unlike
    /// LiteOn's non-standard OEM string. This proves the existing
    /// standard-field-wins branch in `discover_power_supplies` already covers
    /// Delta with no vendor-specific code: every supply emits
    /// `powersupply_capacity` from the standard field while the OEM fallback
    /// stays unused. Asserting only that `oem_capacity_watts` is `None` would
    /// hold for any non-LiteOn chassis regardless of the standard field, so
    /// the emitted metric is the observation that can fail.
    #[tokio::test]
    async fn delta_supplies_resolve_capacity_from_standard_field() {
        let h = bmc_mock::test_support::delta_powershelf_bmc().await;
        let chassis = h
            .service_root
            .chassis()
            .await
            .expect("chassis collection")
            .expect("chassis collection is present")
            .members()
            .await
            .expect("chassis members")
            .into_iter()
            .next()
            .expect("fixture has one chassis");
        let collector = EntityDiscoveryCollector::<TestBmc> {
            endpoint: Arc::new(test_endpoint(mac("00:11:22:33:44:66"))),
            bmc: h.bmc.clone(),
            shared: Arc::new(ArcSwapOption::empty()),
            request_concurrency: 2,
            collect_shelf_power: true,
            gpu_identity: false,
            resource_status_sink: None,
            event_context: test_event_context(),
            generation: 0,
        };
        let fetch_failures = AtomicUsize::new(0);
        let mut entities = Vec::new();
        let mut sensor_ids = HashSet::new();
        collector
            .discover_power_supplies(
                &Arc::new(chassis),
                &fetch_failures,
                &mut entities,
                &mut sensor_ids,
            )
            .await;

        let supplies: Vec<_> = entities
            .iter()
            .filter_map(|entity| match entity {
                DiscoveredEntity::PowerSupply {
                    oem_capacity_watts, ..
                } => Some((*oem_capacity_watts, entity.derived_metrics())),
                _ => None,
            })
            .collect();

        assert_eq!(supplies.len(), 6, "Delta fixture exposes 6 PSU bays");
        for (oem_capacity_watts, metrics) in &supplies {
            let capacity: Vec<_> = metrics
                .iter()
                .filter(|metric| metric.metric_type == "powersupply_capacity")
                .map(|metric| (metric.unit, metric.value))
                .collect();

            assert_eq!(capacity, vec![("watts", 5500.0)]);
            assert_eq!(
                *oem_capacity_watts, None,
                "the OEM fallback must stay unused when the standard field is present"
            );
        }

        assert_eq!(fetch_failures.load(Ordering::Relaxed), 0);
    }

    /// A Delta shelf advertises no `Systems` collection and answers 404 at
    /// `/redfish/v1/Systems`. nv-redfish files a vendor-less Redfish 1.9.0
    /// service root under its anonymous quirk bucket and guesses that URL
    /// anyway, so a full discovery iteration must not turn the 404 into a
    /// fatal error: the six supplies and the shelf chassis must still be
    /// published.
    #[tokio::test]
    async fn delta_shelf_full_discovery_publishes_supplies_without_systems() {
        let h = bmc_mock::test_support::delta_powershelf_bmc().await;
        let collector = EntityDiscoveryCollector::<TestBmc> {
            endpoint: Arc::new(test_endpoint(mac("00:11:22:33:44:68"))),
            bmc: h.bmc.clone(),
            shared: Arc::new(ArcSwapOption::empty()),
            request_concurrency: 2,
            collect_shelf_power: true,
            gpu_identity: false,
            resource_status_sink: None,
            event_context: test_event_context(),
            generation: 0,
        };
        let fetch_failures = AtomicUsize::new(0);

        let entities = collector
            .discover_entities(&fetch_failures)
            .await
            .expect("a shelf without /redfish/v1/Systems must still be discovered");

        let supplies = entities
            .iter()
            .filter(|entity| matches!(entity, DiscoveredEntity::PowerSupply { .. }))
            .count();
        let shelf_chassis = entities
            .iter()
            .filter(|entity| {
                matches!(
                    entity,
                    DiscoveredEntity::Chassis {
                        shelf_power: Some(_),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(supplies, 6, "Delta fixture exposes 6 PSU bays");
        assert_eq!(
            shelf_chassis, 1,
            "the shelf chassis carries the shelf power evidence"
        );
        assert_eq!(fetch_failures.load(Ordering::Relaxed), 0);
    }

    /// LiteOn shelves do serve `/redfish/v1/Systems`, holding a system with no
    /// processors, memory or drives. Skipping the Systems lookup on shelf
    /// endpoints must leave what discovery publishes for them unchanged.
    #[tokio::test]
    async fn liteon_shelf_full_discovery_publishes_supplies() {
        let h = liteon_powershelf_bmc().await;
        let collector = EntityDiscoveryCollector::<TestBmc> {
            endpoint: Arc::new(test_endpoint(mac("00:11:22:33:44:69"))),
            bmc: h.bmc.clone(),
            shared: Arc::new(ArcSwapOption::empty()),
            request_concurrency: 2,
            collect_shelf_power: true,
            gpu_identity: false,
            resource_status_sink: None,
            event_context: test_event_context(),
            generation: 0,
        };
        let fetch_failures = AtomicUsize::new(0);

        let entities = collector
            .discover_entities(&fetch_failures)
            .await
            .expect("LiteOn shelf discovery");

        let supplies = entities
            .iter()
            .filter(|entity| matches!(entity, DiscoveredEntity::PowerSupply { .. }))
            .count();
        let shelf_chassis = entities
            .iter()
            .filter(|entity| {
                matches!(
                    entity,
                    DiscoveredEntity::Chassis {
                        shelf_power: Some(_),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(supplies, 6, "LiteOn fixture exposes 6 PSU bays");
        assert_eq!(
            shelf_chassis, 1,
            "the shelf chassis carries the shelf power evidence"
        );
        assert_eq!(fetch_failures.load(Ordering::Relaxed), 0);
    }

    /// Delta reports commanded PSU power state and fan speed target only
    /// under the OEM extension; this proves discovery collects both and
    /// that a shelf with a mixed on/off PSU set reports each supply's own
    /// value rather than one shelf-wide value.
    #[tokio::test]
    async fn delta_supplies_resolve_oem_power_and_fan_speed() {
        let h = bmc_mock::test_support::delta_powershelf_bmc_with_psu_power(vec![
            true, true, false, true, true, true,
        ])
        .await;
        let chassis = h
            .service_root
            .chassis()
            .await
            .expect("chassis collection")
            .expect("chassis collection is present")
            .members()
            .await
            .expect("chassis members")
            .into_iter()
            .next()
            .expect("fixture has one chassis");
        let collector = EntityDiscoveryCollector::<TestBmc> {
            endpoint: Arc::new(test_endpoint(mac("00:11:22:33:44:77"))),
            bmc: h.bmc.clone(),
            shared: Arc::new(ArcSwapOption::empty()),
            request_concurrency: 2,
            collect_shelf_power: true,
            gpu_identity: false,
            resource_status_sink: None,
            event_context: test_event_context(),
            generation: 0,
        };
        let fetch_failures = AtomicUsize::new(0);
        let mut entities = Vec::new();
        let mut sensor_ids = HashSet::new();
        collector
            .discover_power_supplies(
                &Arc::new(chassis),
                &fetch_failures,
                &mut entities,
                &mut sensor_ids,
            )
            .await;

        let mut power_by_id: BTreeMap<String, Option<bool>> = BTreeMap::new();
        let mut fan_speed_by_id: BTreeMap<String, Option<i64>> = BTreeMap::new();
        for entity in &entities {
            if let DiscoveredEntity::PowerSupply {
                entity,
                oem_power_output,
                oem_fan_speed_target_percent,
                ..
            } = entity
            {
                power_by_id.insert(entity.raw().id.to_string(), *oem_power_output);
                fan_speed_by_id.insert(entity.raw().id.to_string(), *oem_fan_speed_target_percent);
            }
        }

        let expected_power: BTreeMap<String, Option<bool>> = [
            ("PowerSupplyUnit 1", true),
            ("PowerSupplyUnit 2", true),
            ("PowerSupplyUnit 3", false),
            ("PowerSupplyUnit 4", true),
            ("PowerSupplyUnit 5", true),
            ("PowerSupplyUnit 6", true),
        ]
        .into_iter()
        .map(|(id, v)| (id.to_string(), Some(v)))
        .collect();
        assert_eq!(power_by_id, expected_power);
        assert!(
            fan_speed_by_id.values().all(|v| *v == Some(0)),
            "a PSU-controlled fan reports FanSpeedTarget 0, which must stay \
             distinguishable from an absent field: {fan_speed_by_id:?}"
        );
        assert_eq!(fetch_failures.load(Ordering::Relaxed), 0);
    }

    /// Resolve a GPU identity for every processor the mock BMC exposes, keyed by
    /// processor id, and return the `@odata.id`s of the GPUs among them. Mirrors
    /// what the discovery collector does over the systems it enumerates.
    async fn identities_by_processor(
        h: &TestBmcHandle,
    ) -> (BTreeMap<String, Option<GpuIdentity>>, HashSet<String>) {
        let systems = h
            .service_root
            .systems()
            .await
            .expect("systems collection")
            .expect("systems collection is present");

        let mut identities = BTreeMap::new();
        let mut gpu_processors = HashSet::new();
        for system in systems.members().await.expect("system members") {
            for processor in system
                .processors()
                .await
                .expect("processors")
                .unwrap_or_default()
            {
                if is_gpu_processor::<TestBmc>(&processor) {
                    gpu_processors.insert(processor.raw().odata_id.to_string());
                }
                identities.insert(
                    processor.raw().id.clone(),
                    gpu_identity_from_processor::<TestBmc>(&processor),
                );
            }
        }
        (identities, gpu_processors)
    }

    /// Resolve a GPU identity for every chassis the mock BMC exposes, keyed by
    /// chassis id, against the GPU processors discovered first.
    async fn identities_by_chassis(
        h: &TestBmcHandle,
        gpu_processors: &HashSet<String>,
    ) -> BTreeMap<String, Option<GpuIdentity>> {
        let chassis_list = h
            .service_root
            .chassis()
            .await
            .expect("chassis collection")
            .expect("chassis collection is present");

        let mut identities = BTreeMap::new();
        for chassis in chassis_list.members().await.expect("chassis members") {
            identities.insert(
                chassis.raw().id.clone(),
                gpu_identity_from_chassis::<TestBmc>(&chassis, gpu_processors),
            );
        }
        identities
    }

    fn assert_distinct_uuids(identities: &[(&String, &GpuIdentity)], expected: usize) {
        let uuids: std::collections::BTreeSet<_> = identities
            .iter()
            .filter_map(|(_, identity)| identity.uuid.clone())
            .collect();
        assert_eq!(
            uuids.len(),
            expected,
            "each GPU must report a distinct UUID; a shared UUID would make the label useless"
        );
    }

    /// The path that carries GPU sensor metrics on real HGX hardware, where GPU
    /// sensors are attributed to `Processor` entities rather than to the chassis.
    #[tokio::test]
    async fn dgx_h100_resolves_identity_for_every_gpu_processor() {
        let (identities, gpu_processors) =
            identities_by_processor(&nvidia_dgx_h100_bmc().await).await;

        let gpus: Vec<_> = identities
            .iter()
            .filter_map(|(id, identity)| identity.as_ref().map(|i| (id, i)))
            .collect();
        assert_eq!(gpus.len(), 8, "DGX H100 exposes 8 GPU processors");
        assert_eq!(gpu_processors.len(), 8);

        for (processor_id, identity) in &gpus {
            assert!(identity.uuid.is_some(), "{processor_id} must carry a UUID");
            assert!(
                identity.serial.is_some(),
                "{processor_id} must carry a serial"
            );
            assert_eq!(
                identity.model.as_deref(),
                Some("H100 80GB HBM3"),
                "{processor_id} model"
            );
        }

        assert_distinct_uuids(&gpus, 8);
    }

    #[tokio::test]
    async fn dgx_h100_resolves_identity_for_every_gpu_chassis() {
        let h = nvidia_dgx_h100_bmc().await;
        let (_, gpu_processors) = identities_by_processor(&h).await;
        let identities = identities_by_chassis(&h, &gpu_processors).await;

        let gpus: Vec<_> = identities
            .iter()
            .filter_map(|(id, identity)| identity.as_ref().map(|i| (id, i)))
            .collect();
        assert_eq!(gpus.len(), 8, "DGX H100 exposes 8 GPU chassis");

        for (chassis_id, identity) in &gpus {
            assert!(identity.uuid.is_some(), "{chassis_id} must carry a UUID");
            assert!(
                identity.serial.is_some(),
                "{chassis_id} must carry a serial"
            );
            assert_eq!(
                identity.model.as_deref(),
                Some("H100 80GB HBM3"),
                "{chassis_id} model"
            );
            assert!(
                identity.chassis_serial.is_some(),
                "{chassis_id} must carry the GPU module chassis serial"
            );
        }

        assert_distinct_uuids(&gpus, 8);
    }

    /// The chassis and the processor must agree, since a sensor attributed to one
    /// and a log record attributed to the other describe the same physical GPU.
    #[tokio::test]
    async fn dgx_h100_chassis_and_processor_agree_on_identity() {
        let h = nvidia_dgx_h100_bmc().await;
        let (by_processor, gpu_processors) = identities_by_processor(&h).await;
        let by_chassis = identities_by_chassis(&h, &gpu_processors).await;

        for slot in 1..=8 {
            let processor = by_processor
                .get(&format!("GPU_SXM_{slot}"))
                .and_then(Option::as_ref)
                .expect("GPU processor identity");
            let chassis = by_chassis
                .get(&format!("HGX_GPU_SXM_{slot}"))
                .and_then(Option::as_ref)
                .expect("GPU chassis identity");

            assert_eq!(processor.uuid, chassis.uuid, "slot {slot} UUID");
            assert_eq!(processor.serial, chassis.serial, "slot {slot} serial");
            assert_eq!(processor.model, chassis.model, "slot {slot} model");
        }
    }

    #[tokio::test]
    async fn non_gpu_resources_resolve_no_identity() {
        let h = nvidia_dgx_h100_bmc().await;
        let (by_processor, gpu_processors) = identities_by_processor(&h).await;
        let by_chassis = identities_by_chassis(&h, &gpu_processors).await;

        for (processor_id, identity) in &by_processor {
            if processor_id.starts_with("GPU_") {
                continue;
            }
            assert!(
                identity.is_none(),
                "{processor_id} is not a GPU but resolved {identity:?}"
            );
        }

        for (chassis_id, identity) in &by_chassis {
            if chassis_id.starts_with("HGX_GPU_SXM_") {
                continue;
            }
            assert!(
                identity.is_none(),
                "{chassis_id} is not a GPU chassis but resolved {identity:?}"
            );
        }
    }

    #[tokio::test]
    async fn gb200_resolves_identity_for_every_gpu() {
        let h = wiwynn_gb200_bmc().await;
        let (by_processor, gpu_processors) = identities_by_processor(&h).await;
        let by_chassis = identities_by_chassis(&h, &gpu_processors).await;

        let processors: Vec<_> = by_processor
            .iter()
            .filter_map(|(id, identity)| identity.as_ref().map(|i| (id, i)))
            .collect();
        let chassis: Vec<_> = by_chassis
            .iter()
            .filter_map(|(id, identity)| identity.as_ref().map(|i| (id, i)))
            .collect();

        assert_eq!(processors.len(), 4, "Wiwynn GB200 exposes 4 GPU processors");
        assert_eq!(chassis.len(), 4, "Wiwynn GB200 exposes 4 GPU chassis");

        assert_distinct_uuids(&processors, 4);
        assert_distinct_uuids(&chassis, 4);
    }
}
