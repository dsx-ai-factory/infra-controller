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

use std::cell::RefCell;
use std::sync::Arc;

use nv_redfish::core::{ODataId, Raw};
use nv_redfish::schema::sensor::Sensor;
use nv_telemetry_redfish::{EventFrames, RedfishService, RedfishTransport, TransportFault};
use serde_json::Value;

use crate::HealthError;
use crate::bmc::{BmcClient, sensor_transport_failure};

pub(super) struct SensorSource<'a> {
    bmc: &'a BmcClient,
    service: Option<RedfishService<SensorTransport>>,
}

tokio::task_local! {
    static SENSOR_READ_ERROR: RefCell<Option<HealthError>>;
}

impl<'a> SensorSource<'a> {
    pub(super) fn new(bmc: &'a Arc<BmcClient>, probe_only: bool) -> Self {
        // A recovery probe must reach the protected sensor directly.
        let service = if probe_only {
            None
        } else {
            bmc.service_root_snapshot().map(|root| {
                RedfishService::new(SensorTransport {
                    bmc: bmc.clone(),
                    root,
                })
            })
        };

        Self { bmc, service }
    }

    pub(super) async fn read(&self, uri: &str) -> Result<Arc<Sensor>, HealthError> {
        let document = if let Some(service) = &self.service {
            SENSOR_READ_ERROR
                .scope(RefCell::new(None), async {
                    service.read_sensor_source(uri).await.map_err(|error| {
                        SENSOR_READ_ERROR
                            .with(|reason| reason.borrow_mut().take())
                            .unwrap_or_else(|| {
                                HealthError::GenericError(format!("Redfish sensor read: {error:?}"))
                            })
                    })
                })
                .await?
        } else {
            // Use the same cached document as a normal filtered read.
            self.bmc
                .get_sensor_document(&ODataId::from(uri.to_owned()))
                .await?
        };

        Ok(Arc::new(serde_json::from_value(document)?))
    }
}

pub(super) fn is_chassis_sensor(uri: &str) -> bool {
    let Some((chassis, sensor)) = uri
        .strip_prefix("/redfish/v1/Chassis/")
        .and_then(|path| path.split_once("/Sensors/"))
    else {
        return false;
    };

    [chassis, sensor]
        .into_iter()
        .all(|id| !id.is_empty() && !id.contains(['/', '?', '#']) && !matches!(id, "." | ".."))
}

struct SensorTransport {
    bmc: Arc<BmcClient>,
    root: Arc<Raw>,
}

impl RedfishTransport for SensorTransport {
    async fn get(&self, uri: &str) -> Result<Value, TransportFault> {
        let id = ODataId::from(uri.to_owned());

        // Discovery already read the root. Reclassification adds no BMC request.
        if id == ODataId::service_root() {
            return Ok(self.root.value().clone());
        }

        self.bmc.get_sensor_document(&id).await.map_err(|error| {
            let (fault, detail) = sensor_transport_failure(error);

            SENSOR_READ_ERROR.with(|reason| *reason.borrow_mut() = detail);
            fault
        })
    }

    async fn events(&self, _: &str, _: Option<&str>) -> Result<EventFrames, TransportFault> {
        Err(TransportFault::Client)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::is_chassis_sensor;

    #[test]
    fn source_uri_is_a_chassis_sensor_resource() {
        value_scenarios!(is_chassis_sensor:
            "chassis sensor" {
                "/redfish/v1/Chassis/HGX_GPU_0/Sensors/HGX_GPU_0_Power_0" => true,
            }

            "legacy reader" {
                "/redfish/v1/Systems/System/Sensors/Power" => false,
                "/redfish/v1/Chassis/HGX_GPU_0/Sensors" => false,
                "/redfish/v1/Chassis//Sensors/Power" => false,
                "/redfish/v1/Chassis/HGX_GPU_0/Sensors/Power/Reading" => false,
                "/redfish/v1/Chassis/HGX_GPU_0/Sensors/Power?$select=Reading" => false,
            }
        );
    }
}
