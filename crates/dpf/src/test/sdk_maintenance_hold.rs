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

//! Tests for releasing the DPF maintenance hold annotation.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use kube::core::ObjectMeta;
use serde_json::{Value, json};

use super::helpers::Collector;
use crate::crds::dpunodemaintenances_generated::*;
use crate::error::DpfError;
use crate::repository::{
    DpfOperatorConfigRepository, DpuNodeMaintenanceRepository, K8sConfigRepository,
};
use crate::sdk::{DpfSdkBuilder, HOLD_ANNOTATION};

const TEST_NS: &str = "sdk-maintenance-ns";

#[derive(Clone, Default)]
struct MaintenanceHoldMock {
    maintenances: Arc<RwLock<BTreeMap<String, DPUNodeMaintenance>>>,
    patches: Arc<Collector<Value>>,
}

impl MaintenanceHoldMock {
    fn insert(&self, m: &DPUNodeMaintenance) {
        let key = m.metadata.name.clone().unwrap_or_default();
        self.maintenances.write().unwrap().insert(key, m.clone());
    }

    fn get(&self, name: &str) -> Option<DPUNodeMaintenance> {
        self.maintenances.read().unwrap().get(name).cloned()
    }
}

#[async_trait]
impl DpuNodeMaintenanceRepository for MaintenanceHoldMock {
    async fn get(&self, name: &str, _: &str) -> Result<Option<DPUNodeMaintenance>, DpfError> {
        Ok(self.maintenances.read().unwrap().get(name).cloned())
    }
    async fn patch(&self, name: &str, _: &str, patch: serde_json::Value) -> Result<(), DpfError> {
        self.patches.push(patch.clone());
        let mut store = self.maintenances.write().unwrap();
        let m = store.get_mut(name).ok_or_else(|| {
            DpfError::KubeError(kube::Error::Api(Box::new(
                kube::core::Status::failure(&format!("{name} not found"), "NotFound")
                    .with_code(404),
            )))
        })?;
        // Model a rejected metadata precondition. The API server chooses the
        // validation error when a particular object or revision has changed.
        for (field, current) in [
            ("uid", m.metadata.uid.as_deref()),
            ("resourceVersion", m.metadata.resource_version.as_deref()),
        ] {
            if let Some(expected) = patch["metadata"][field].as_str()
                && current != Some(expected)
            {
                return Err(DpfError::KubeError(kube::Error::Api(Box::new(
                    kube::core::Status::failure("changed maintenance hold", "Conflict")
                        .with_code(409),
                ))));
            }
        }
        if let Some(annos) = patch
            .pointer("/metadata/annotations")
            .and_then(|v| v.as_object())
        {
            let m_annos = m.metadata.annotations.get_or_insert_with(BTreeMap::new);
            for (k, v) in annos {
                if v.is_null() {
                    m_annos.remove(k);
                } else if let Some(s) = v.as_str() {
                    m_annos.insert(k.clone(), s.to_string());
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl K8sConfigRepository for MaintenanceHoldMock {
    async fn create_configmap(
        &self,
        _name: &str,
        _ns: &str,
        _data: BTreeMap<String, String>,
    ) -> Result<bool, DpfError> {
        Ok(true)
    }

    async fn get_configmap(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<BTreeMap<String, String>>, DpfError> {
        Ok(None)
    }
    async fn apply_configmap(
        &self,
        _: &str,
        _: &str,
        _: BTreeMap<String, String>,
    ) -> Result<(), DpfError> {
        Ok(())
    }
    async fn get_secret(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<BTreeMap<String, Vec<u8>>>, DpfError> {
        Ok(None)
    }
    async fn create_secret_if_absent(
        &self,
        _: &str,
        _: &str,
        _: BTreeMap<String, Vec<u8>>,
    ) -> Result<(), DpfError> {
        Ok(())
    }
}

#[async_trait]
impl DpfOperatorConfigRepository for MaintenanceHoldMock {
    async fn get_version(&self, _: &str, _: &str) -> Result<String, DpfError> {
        Ok(super::helpers::DPF_VERSION.to_string())
    }

    async fn get(
        &self,
        _name: &str,
        _ns: &str,
    ) -> Result<Option<crate::crds::dpfoperatorconfigs_generated::DPFOperatorConfig>, DpfError>
    {
        Ok(None)
    }

    async fn patch(&self, _: &str, _: &str, _: serde_json::Value) -> Result<(), DpfError> {
        Ok(())
    }
}

/// An operator-created hold at its first observed Kubernetes revision.
fn held_maintenance() -> DPUNodeMaintenance {
    DPUNodeMaintenance {
        metadata: ObjectMeta {
            name: Some("node-host-001-hold".into()),
            namespace: Some(TEST_NS.into()),
            uid: Some("original".into()),
            resource_version: Some("1".into()),
            annotations: Some(BTreeMap::from([(HOLD_ANNOTATION.into(), "true".into())])),
            ..Default::default()
        },
        spec: DpuNodeMaintenanceSpec {
            dpu_node_name: "node-host-001".into(),
            node_effect: None,
            requestor: None,
        },
        status: None,
    }
}

#[tokio::test]
async fn test_release_maintenance_hold_sets_annotation_false() {
    let mock = MaintenanceHoldMock::default();
    let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NS, String::new())
        .build_without_resources()
        .await
        .unwrap();
    mock.insert(&held_maintenance());

    // Verify hold is true
    let m = mock.get("node-host-001-hold").unwrap();
    assert_eq!(
        m.metadata
            .annotations
            .as_ref()
            .unwrap()
            .get(HOLD_ANNOTATION)
            .map(String::as_str),
        Some("true")
    );

    // Release the maintenance hold
    sdk.release_maintenance_hold("node-host-001").await.unwrap();

    // Hold annotation should now be "false"
    let m = mock.get("node-host-001-hold").unwrap();
    assert_eq!(
        m.metadata
            .annotations
            .as_ref()
            .unwrap()
            .get(HOLD_ANNOTATION)
            .map(String::as_str),
        Some("false")
    );
    assert_eq!(
        sdk.observe_maintenance_hold("node-host-001").await.unwrap(),
        None
    );
    // Another provisioning poll of the open hold must issue no further PATCH.
    sdk.release_maintenance_hold("node-host-001").await.unwrap();
    assert_eq!(mock.patches.len(), 1);
}

/// Recreating the maintenance under the same node name invalidates the
/// earlier release. A fresh observation is needed to release the replacement.
#[tokio::test]
async fn observed_release_cannot_open_a_replacement_maintenance_hold() {
    let mock = MaintenanceHoldMock::default();
    let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NS, String::new())
        .build_without_resources()
        .await
        .unwrap();
    let mut hold = held_maintenance();
    mock.insert(&hold);
    let original = sdk
        .observe_maintenance_hold("node-host-001")
        .await
        .unwrap()
        .unwrap();
    hold.metadata.uid = Some("replacement".into());
    hold.metadata.resource_version = Some("2".into());
    mock.insert(&hold);

    let error = sdk
        .release_observed_maintenance_hold("node-host-001", &original)
        .await
        .unwrap_err();
    assert!(error.is_already_exists_or_conflict());
    assert_eq!(
        mock.patches.all(),
        [json!({"metadata": {
            "uid": "original", "resourceVersion": "1", "annotations": {HOLD_ANNOTATION: "false"}
        }})]
    );
    let replacement = sdk
        .observe_maintenance_hold("node-host-001")
        .await
        .unwrap()
        .unwrap();
    sdk.release_observed_maintenance_hold("node-host-001", &replacement)
        .await
        .unwrap();
    assert_eq!(
        sdk.observe_maintenance_hold("node-host-001").await.unwrap(),
        None
    );
}

/// DPF installs a hold when it reconciles an object without the annotation.
/// Provisioning must explicitly release that object at its observed revision.
#[tokio::test]
async fn releasing_an_unannotated_maintenance_requires_its_revision() {
    let mock = MaintenanceHoldMock::default();
    let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NS, String::new())
        .build_without_resources()
        .await
        .unwrap();
    let mut hold = held_maintenance();
    hold.metadata.annotations = None;
    hold.metadata.resource_version = None;
    mock.insert(&hold);
    let error = sdk
        .observe_maintenance_hold("node-host-001")
        .await
        .unwrap_err();
    assert!(
        matches!(error, DpfError::InvalidState(message) if message.contains("resourceVersion"))
    );

    assert!(mock.patches.all().is_empty());
    hold.metadata.resource_version = Some("2".into());
    mock.insert(&hold);
    sdk.release_maintenance_hold("node-host-001").await.unwrap();
    assert_eq!(
        mock.patches.all(),
        [json!({"metadata": {
            "uid": "original", "resourceVersion": "2", "annotations": {HOLD_ANNOTATION: "false"}
        }})]
    );
}

#[tokio::test]
async fn test_release_maintenance_hold_noop_when_cr_missing() {
    let mock = MaintenanceHoldMock::default();
    let sdk = DpfSdkBuilder::new(mock.clone(), TEST_NS, String::new())
        .build_without_resources()
        .await
        .unwrap();

    // With no object to observe, even the first provisioning poll skips PATCH.
    sdk.release_maintenance_hold("node-host-001").await.unwrap();
    assert_eq!(mock.patches.len(), 0);

    // Deletion after observation settles exactly one attempt for the original
    // object. A retry by name could open a replacement.
    mock.insert(&held_maintenance());
    let observed = sdk
        .observe_maintenance_hold("node-host-001")
        .await
        .unwrap()
        .unwrap();
    mock.maintenances
        .write()
        .unwrap()
        .remove("node-host-001-hold")
        .unwrap();
    sdk.release_observed_maintenance_hold("node-host-001", &observed)
        .await
        .unwrap();
    assert_eq!(
        mock.patches.all(),
        [json!({"metadata": {
            "uid": "original", "resourceVersion": "1", "annotations": {HOLD_ANNOTATION: "false"}
        }})]
    );
}
