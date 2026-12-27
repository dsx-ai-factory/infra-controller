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

//! Mutable settings and snapshots for a BMC manager.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::ilo::event_log::IntegratedEventLog;
use crate::json::json_patch;

pub(crate) struct ManagerState {
    network: Mutex<NetworkProtocolState>,
    overrides: Mutex<Value>,
    host_interface_overrides: Mutex<HashMap<String, Value>>,
    pub(crate) integrated_event_log: Option<IntegratedEventLog>,
}

#[derive(Clone)]
pub(crate) struct NetworkProtocolState {
    pub(crate) ipmi_enabled: bool,
    pub(crate) ipmi_port: Option<u16>,
    pub(crate) ntp_enabled: bool,
    pub(crate) ntp_servers: Vec<String>,
    /// iLO's host KCS access, reported only by iLO managers.
    pub(crate) kcs_enabled: bool,
}

impl Default for NetworkProtocolState {
    fn default() -> Self {
        Self {
            ipmi_enabled: false,
            ipmi_port: None,
            ntp_enabled: true,
            ntp_servers: Vec::new(),
            kcs_enabled: false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedManagerState {
    overrides: Value,
    host_interfaces: HashMap<String, Value>,
}

impl PersistedManagerState {
    pub(crate) fn is_valid(&self, mut has_host_interface: impl FnMut(&str) -> bool) -> bool {
        self.overrides.is_object()
            && self
                .host_interfaces
                .iter()
                .all(|(id, value)| value.is_object() && has_host_interface(id))
    }
}

impl ManagerState {
    pub(crate) fn new(integrated_event_log: Option<IntegratedEventLog>) -> Self {
        Self {
            network: Mutex::default(),
            overrides: Mutex::new(json!({})),
            host_interface_overrides: Mutex::default(),
            integrated_event_log,
        }
    }

    pub(crate) fn snapshot(&self) -> PersistedManagerState {
        PersistedManagerState {
            overrides: self.overrides(),
            host_interfaces: self
                .host_interface_overrides
                .lock()
                .expect("mutex poisoned")
                .clone(),
        }
    }

    pub(crate) fn restore(&self, saved: &PersistedManagerState) {
        *self.overrides.lock().expect("mutex poisoned") = saved.overrides.clone();
        *self
            .host_interface_overrides
            .lock()
            .expect("mutex poisoned") = saved.host_interfaces.clone();
    }

    pub(crate) fn reset_to_defaults(&self) {
        *self.overrides.lock().expect("mutex poisoned") = json!({});
        self.host_interface_overrides
            .lock()
            .expect("mutex poisoned")
            .clear();
        let mut network = self.network.lock().expect("mutex poisoned");
        // The simulator endpoint determines the factory IPMI default.
        *network = NetworkProtocolState {
            ipmi_enabled: network.ipmi_port.is_some(),
            ipmi_port: network.ipmi_port,
            ..Default::default()
        };
    }

    pub(crate) fn network_protocol(&self) -> NetworkProtocolState {
        self.network.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn set_ipmi_endpoint(&self, port: Option<u16>) {
        let mut network = self.network.lock().expect("mutex poisoned");
        network.ipmi_port = port;
        network.ipmi_enabled = port.is_some();
    }

    pub(crate) fn patch_network_protocol(
        &self,
        ipmi_enabled: Option<bool>,
        ntp_enabled: Option<bool>,
        ntp_servers: Option<Vec<String>>,
        kcs_enabled: Option<bool>,
    ) {
        let mut network = self.network.lock().expect("mutex poisoned");
        if let Some(enabled) = ipmi_enabled {
            network.ipmi_enabled = enabled;
        }
        if let Some(enabled) = kcs_enabled {
            network.kcs_enabled = enabled;
        }
        if let Some(enabled) = ntp_enabled {
            network.ntp_enabled = enabled;
        }
        if let Some(servers) = ntp_servers {
            network.ntp_servers = servers;
        }
    }

    pub(crate) fn overrides(&self) -> Value {
        self.overrides.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn patch(&self, patch: Value) {
        json_patch(&mut self.overrides.lock().expect("mutex poisoned"), patch);
    }

    pub(crate) fn host_interface_override(&self, id: &str) -> Option<Value> {
        self.host_interface_overrides
            .lock()
            .expect("mutex poisoned")
            .get(id)
            .cloned()
    }

    pub(crate) fn patch_host_interface(&self, id: &str, patch: Value) {
        let mut overrides = self
            .host_interface_overrides
            .lock()
            .expect("mutex poisoned");
        let current = overrides.entry(id.to_owned()).or_insert_with(|| json!({}));
        json_patch(current, patch);
    }
}
